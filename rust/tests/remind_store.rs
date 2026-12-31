//! Task 2 tests for the reminder store (`cort::remind_store`): table, checked writes, verbs.
//!
//! The store reads the real clock (`SystemTime::now` inside `now_ns`), so dates are computed
//! from today rather than pinned: a pinned future date would rot into `remind_date_past`.

use cort::memory_store::{self, AliasFrom, Ledger, LedgerError};
use cort::remind_store::{self, AddArgs, CloseReason, ListFilter};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
enum Action {
    /// Forward the post (so it commits), then lose both answers.
    ForwardThenTimeout,
    /// Lose the answer without forwarding: the write never lands.
    TimeoutOnly,
    /// A connect failure: the request never left.
    NeverSent,
    /// Forward only the first statement of a pipeline (plus its close), then lose the
    /// answer: the add of an `add --supersedes` pair lands, its close does not.
    ForwardFirstThenTimeout,
    /// Forward only the first statement, then answer with an ordinary SQLITE_BUSY error
    /// entry for the second: the add lands and the close is refused, but the pipeline
    /// answer carries an error, not a lost response.
    ForwardFirstThenBusy,
    /// Forward only the second statement of a pipeline (plus its close), then lose the
    /// answer: an `add --supersedes` close lands without its add.
    ForwardSecondThenTimeout,
    /// Forward only the second statement of a pipeline (plus its close), then answer the
    /// first with an ordinary SQLITE_BUSY error entry: the add is refused while its close
    /// runs alone.
    ForwardSecondThenBusy,
    /// Land the first statement's row first (so the forwarded insert collides with it),
    /// then forward the whole post unchanged.
    CollideFirst,
    /// Land the second statement's row first (so the forwarded close collides with it), then
    /// forward the whole post unchanged: the add lands and the close is refused.
    CollideSecond,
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
            Some(Action::NeverSent) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_never_sent();
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::TimeoutOnly) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::ForwardFirstThenTimeout) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[0].clone(), requests[requests.len() - 1].clone()]);
                self.inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::ForwardFirstThenBusy) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[0].clone(), requests[requests.len() - 1].clone()]);
                let response = self
                    .inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                let landed: Value = serde_json::from_slice(&response).unwrap();
                let out = json!({"results": [
                    landed["results"][0].clone(),
                    {"type": "error", "error": {"code": "SQLITE_BUSY", "message": "SQLITE_BUSY"}, "response": null},
                    {"type": "ok", "response": null},
                ]});
                Ok(out.to_string().into_bytes())
            }
            Some(Action::ForwardSecondThenTimeout) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[1].clone(), requests[requests.len() - 1].clone()]);
                self.inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::ForwardSecondThenBusy) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[1].clone(), requests[requests.len() - 1].clone()]);
                let response = self
                    .inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                let landed: Value = serde_json::from_slice(&response).unwrap();
                let out = json!({"results": [
                    {"type": "error", "error": {"code": "SQLITE_BUSY", "message": "SQLITE_BUSY"}, "response": null},
                    landed["results"][0].clone(),
                    {"type": "ok", "response": null},
                ]});
                Ok(out.to_string().into_bytes())
            }
            Some(Action::CollideFirst) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[0].clone(), requests[requests.len() - 1].clone()]);
                self.inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                self.inner.post(url, body, headers)
            }
            Some(Action::CollideSecond) => {
                let mut value: Value = serde_json::from_slice(body).unwrap();
                let requests = value["requests"].as_array().unwrap().clone();
                value["requests"] =
                    json!([requests[1].clone(), requests[requests.len() - 1].clone()]);
                self.inner
                    .post(url, value.to_string().as_bytes(), headers)?;
                self.inner.post(url, body, headers)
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

/// The store writes a reminder snapshot under `data_dir()` after every successful read; every
/// test in this file points it at one temp directory (set once, before any fixture runs) so
/// none of them touches the real one. Fixtures that share an origin share a project id and so a
/// snapshot file: a test that reads its snapshot back takes its own origin.
fn snapshot_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("CORT_MEMORY_DIR", dir.path());
        dir
    })
    .path()
}

impl Fixture {
    fn new() -> Self {
        Self::with_origin("reminders")
    }

    fn with_origin(name: &str) -> Self {
        snapshot_dir();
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
    fn root(&self) -> &Path {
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
        self.query("SELECT id FROM project_reminders")
            .map(|rows| rows.len())
            .unwrap_or(0)
    }
    /// Writes one event straight through the fixture's transport, as other tests seed rows
    /// (an `add` with a past due_at cannot go through `add_with`).
    fn insert_event(&self, event: &Value) {
        let project = memory_store::project(self.root()).unwrap();
        let body = event.to_string().replace('\'', "''");
        self.query(&format!(
            "INSERT INTO project_reminders VALUES ('{project}', '{}', '{body}')",
            event["id"].as_str().unwrap()
        ))
        .unwrap();
    }
    fn add_args(&self, args: AddArgs) -> Result<Value, LedgerError> {
        remind_store::add_with(self.root(), args, &self.ledger)
    }
    fn add_on(&self, text: &str, on: &str) -> Value {
        self.add_args(args(text, on)).unwrap()
    }
    fn defer(
        &self,
        id: &str,
        on: &str,
        note: Option<String>,
        harness: Option<String>,
    ) -> Result<Value, LedgerError> {
        remind_store::defer_with(self.root(), id, on, note, harness, false, &self.ledger)
    }
    fn defer_dry(&self, id: &str, on: &str, note: Option<String>) -> Result<Value, LedgerError> {
        remind_store::defer_with(self.root(), id, on, note, None, true, &self.ledger)
    }
    fn close(
        &self,
        id: &str,
        reason: CloseReason,
        of: Option<String>,
        by: Option<String>,
        note: Option<String>,
        harness: Option<String>,
    ) -> Result<Value, LedgerError> {
        // #29 ripple: a done close carries its result, so the fixture's plain close
        // supplies one unless the caller gave a note (refusal tests call `close_with`
        // directly to exercise the missing-note shape).
        let note = note.or_else(|| (reason == CloseReason::Done).then(|| "done".into()));
        remind_store::close_with(
            self.root(),
            id,
            reason,
            of,
            by,
            note,
            harness,
            false,
            &self.ledger,
            None,
        )
    }
    fn close_memory(
        &self,
        id: &str,
        reason: CloseReason,
        note: Option<String>,
        memory_key: Option<String>,
        dry_run: bool,
    ) -> Result<Value, LedgerError> {
        remind_store::close_with(
            self.root(),
            id,
            reason,
            None,
            None,
            note,
            None,
            dry_run,
            &self.ledger,
            memory_key,
        )
    }
    fn close_dry(
        &self,
        id: &str,
        reason: CloseReason,
        of: Option<String>,
        by: Option<String>,
        note: Option<String>,
    ) -> Result<Value, LedgerError> {
        let note = note.or_else(|| (reason == CloseReason::Done).then(|| "done".into()));
        remind_store::close_with(
            self.root(),
            id,
            reason,
            of,
            by,
            note,
            None,
            true,
            &self.ledger,
            None,
        )
    }
    fn edit(
        &self,
        id: &str,
        text: &str,
        note: Option<String>,
        dry_run: bool,
    ) -> Result<Value, LedgerError> {
        remind_store::edit_with(self.root(), id, text, note, None, dry_run, &self.ledger)
    }
    fn note_rm(&self, id: &str, n: u32, dry_run: bool) -> Result<Value, LedgerError> {
        remind_store::note_rm_with(self.root(), id, n, None, dry_run, &self.ledger)
    }
    fn list(&self, filter: ListFilter) -> Value {
        remind_store::list_with(self.root(), filter, None, None, &self.ledger).unwrap()
    }
}

fn args(text: &str, on: &str) -> AddArgs {
    AddArgs {
        text: text.into(),
        on: on.into(),
        lead: Some(1),
        blocks: None,
        harness: None,
        force: false,
        supersedes: None,
        wake: None,
        dry_run: false,
    }
}

/// `YYYY-MM-DD+08:00` for the UTC day `days` from today: an explicit offset keeps `due_at`
/// deterministic whatever the host's zone is set to.
fn on_in_days(days: i64) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i128;
    let day = secs.div_euclid(86_400) + i128::from(days);
    // Howard Hinnant's `civil_from_days`, the inverse of the core's `days_from_civil`.
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i128::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}+08:00")
}

fn added_id(out: &Value) -> String {
    assert_eq!(out["outcome"], "added", "{out}");
    out["reminder"]["id"].as_str().unwrap().to_string()
}

fn message(err: LedgerError) -> String {
    match err {
        LedgerError::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

#[test]
fn add_then_list_shows_due_order() {
    let f = Fixture::new();
    let soon = on_in_days(3);
    let later = on_in_days(10);
    // Added out of order: the list is by effective due_at ascending, not by insertion.
    let b = added_id(&f.add_on("ThinkPad hotspot plan", &later));
    let a = added_id(&f.add_on("NUC boot auto-recovery", &soon));
    assert_eq!(a.len(), 16);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    let listed = f.list(ListFilter::Open);
    let reminders = listed["reminders"].as_array().unwrap();
    assert_eq!(reminders.len(), 2, "{listed}");
    assert_eq!(reminders[0]["id"], a.as_str());
    assert_eq!(reminders[0]["on"], json!(&soon[..10]));
    assert_eq!(reminders[0]["utc_offset"], "+08:00");
    assert_eq!(
        reminders[0]["due_at"],
        cort::remind::parse_on(&soon).unwrap().due_at.to_string()
    );
    assert_eq!(reminders[0]["text"], "NUC boot auto-recovery");
    assert_eq!(reminders[0]["lead"], 1);
    assert!(reminders[0]["state"].is_string());
    assert!(reminders[0]["label"].is_string());
    assert!(reminders[0].get("blocks").is_none());
    assert_eq!(reminders[1]["id"], b.as_str());
    assert!(listed.get("orphan_events").is_none());
    assert!(listed.get("events_total").is_none());
}

#[test]
fn add_exists_returns_earlier_without_write() {
    let f = Fixture::new();
    let on = on_in_days(5);
    let first = added_id(&f.add_on("Reboot the NUC", &on));
    let before = f.rows();
    let out = f.add_args(args("reboot NUC", &on)).unwrap();
    assert_eq!(out["outcome"], "exists", "{out}");
    assert_eq!(out["reminder"]["id"], first.as_str());
    assert_eq!(out["reminder"]["on"], json!(&on[..10]));
    assert_eq!(f.rows(), before);
    // The same task filed for another day is written, with the earlier one as similar.
    let other = f.add_args(args("reboot NUC", &on_in_days(12))).unwrap();
    let second = added_id(&other);
    let similar = other["similar"].as_array().unwrap();
    assert_eq!(similar.len(), 1, "{other}");
    assert_eq!(similar[0]["id"], first.as_str());
    let command = similar[0]["duplicate_command"].as_str().unwrap();
    assert!(
        command.contains(&format!("cort remind close {second}")),
        "{command}"
    );
    assert!(
        command.contains(&format!("--reason duplicate --of {first}")),
        "{command}"
    );
    assert_eq!(f.rows(), before + 1);
}

#[test]
fn add_past_refused_before_write() {
    let f = Fixture::new();
    let err = message(f.add_args(args("Too late", &on_in_days(-30))).unwrap_err());
    assert!(err.starts_with("remind_date_past"), "{err}");
    assert_eq!(f.rows(), 0);
    // Refused before any network round trip, not just before the write.
    assert_eq!(f.posts(), 0);
}

#[test]
fn defer_moves_date_and_reply_has_offset() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    let moved = on_in_days(17);
    let out = f
        .defer(
            &id[..8],
            &moved,
            Some("not this Saturday, the next one".into()),
            None,
        )
        .unwrap();
    assert_eq!(out["outcome"], "deferred", "{out}");
    assert_eq!(out["reminder"]["id"], id.as_str());
    assert_eq!(out["reminder"]["on"], json!(&moved[..10]));
    assert_eq!(out["reminder"]["utc_offset"], "+08:00");
    assert_eq!(
        out["reminder"]["due_at"],
        cort::remind::parse_on(&moved).unwrap().due_at.to_string()
    );
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&id), None, &f.ledger).unwrap();
    assert_eq!(one["reminders"][0]["on"], json!(&moved[..10]), "{one}");
    let events = one["reminders"][0]["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{one}");
    assert_eq!(events[0]["kind"], "defer");
    assert_eq!(events[0]["note"], "not this Saturday, the next one");
}

#[test]
fn defer_closed_refused() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    f.close(&id, CloseReason::Done, None, None, None, None)
        .unwrap();
    let before = f.rows();
    let err = message(f.defer(&id, &on_in_days(10), None, None).unwrap_err());
    assert!(err.starts_with("remind_closed"), "{err}");
    assert_eq!(f.rows(), before);
}

#[test]
fn close_done_then_close_again_refused() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    let out = f
        .close(
            &id,
            CloseReason::Done,
            None,
            None,
            None,
            Some("claude-code".into()),
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["reminder"]["state"], "closed");
    assert_eq!(out["reminder"]["label"], "done");
    assert_eq!(out["reminder"]["close"]["reason"], "done");
    assert_eq!(out["reminder"]["close"]["harness"], "claude-code");
    assert_eq!(
        out["reminder"]["close"]["recorded_machine"],
        cort::usage::machine_id()
    );
    let before = f.rows();
    let err = message(
        f.close(&id, CloseReason::Moot, None, None, None, None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_closed"), "{err}");
    assert_eq!(f.rows(), before);
    assert_eq!(
        f.list(ListFilter::Closed)["reminders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn duplicate_requires_of() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let other = added_id(&f.add_on("Upgrade cort on the NUC", &on_in_days(4)));
    let before = f.rows();
    let posts = f.posts();
    let err = message(
        f.close(&id, CloseReason::Duplicate, None, None, None, None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_of_required"), "{err}");
    // `--of` on done or moot is refused: it belongs to duplicate only.
    for reason in [CloseReason::Done, CloseReason::Moot] {
        let err = message(
            f.close(&id, reason, Some(other.clone()), None, None, None)
                .unwrap_err(),
        );
        assert!(err.starts_with("remind_of_unexpected"), "{err}");
    }
    // Both shapes are refused from the arguments alone, before any read.
    assert_eq!(f.posts(), posts);
    assert_eq!(f.rows(), before);
    let out = f
        .close(
            &id,
            CloseReason::Duplicate,
            Some(other[..8].to_string()),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["reminder"]["close"]["of"], other.as_str());
    assert_eq!(out["reminder"]["close"]["reason"], "duplicate");
    // The closed label names the kept reminder (issue #12 made this symmetric with
    // superseded's `by`).
    assert_eq!(
        out["reminder"]["label"],
        format!("duplicate of {}", &other[..8])
    );
}

/// Issue #12: `superseded` needs `--by`, resolves it like `--of`, refuses self-reference, and
/// the reply, the list and the lean line name the newer reminder.
#[test]
fn superseded_requires_by_resolves_it_and_names_the_newer_reminder() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let newer = added_id(&f.add_on("Reboot the NUC after the move", &on_in_days(4)));
    let before = f.rows();
    let posts = f.posts();
    // The shape refusals fire from the arguments alone, before any read.
    let err = message(
        f.close(&id, CloseReason::Superseded, None, None, None, None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_by_required"), "{err}");
    // `--by` on any other reason is refused, with or without the reason's own flag.
    for (reason, of) in [
        (CloseReason::Done, None),
        (CloseReason::Moot, None),
        (CloseReason::Duplicate, Some(newer.clone())),
    ] {
        let err = message(
            f.close(&id, reason, of, Some(newer.clone()), None, None)
                .unwrap_err(),
        );
        assert!(err.starts_with("remind_by_unexpected"), "{err}");
    }
    // `--of` on superseded stays refused, as before.
    let err = message(
        f.close(
            &id,
            CloseReason::Superseded,
            Some(newer.clone()),
            Some(newer.clone()),
            None,
            None,
        )
        .unwrap_err(),
    );
    assert!(err.starts_with("remind_of_unexpected"), "{err}");
    // Every shape refusal above came from the arguments alone, before any read.
    assert_eq!((f.rows(), f.posts()), (before, posts));
    // A reminder cannot be superseded by itself, by prefix or full id (this one reads the
    // fold, to resolve the prefix).
    for prefix in [&id[..8], id.as_str()] {
        let err = message(
            f.close(
                &id,
                CloseReason::Superseded,
                None,
                Some(prefix.to_string()),
                None,
                None,
            )
            .unwrap_err(),
        );
        assert!(
            err.starts_with("remind_by_unexpected")
                && err.contains("cannot be superseded by itself"),
            "{err}"
        );
    }
    // The happy path: the prefix resolves to the full id and the event stores it in `by`.
    let out = f
        .close(
            &id,
            CloseReason::Superseded,
            None,
            Some(newer[..8].to_string()),
            Some("re-filed for after the move".into()),
            None,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["reminder"]["close"]["reason"], "superseded");
    assert_eq!(out["reminder"]["close"]["by"], newer.as_str());
    assert_eq!(out["reminder"]["close"]["of"], Value::Null);
    assert_eq!(
        out["reminder"]["label"],
        format!("superseded by {}", &newer[..8])
    );
    // The stored body carries `by`, and `list --closed` and `list <id>` read it back.
    let body = stored(&f, out["reminder"]["close"]["id"].as_str().unwrap());
    assert_eq!(body["by"], newer.as_str());
    let closed = f.list(ListFilter::Closed);
    assert_eq!(
        closed["reminders"][0]["label"],
        format!("superseded by {}", &newer[..8])
    );
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&id), None, &f.ledger).unwrap();
    assert_eq!(one["reminders"][0]["close"]["by"], newer.as_str());
    // The lean close line names the newer reminder too.
    assert_eq!(
        remind_store::render_lean("close", &out),
        format!("closed {id} superseded by {}\n", &newer[..8])
    );
    // A plain close keeps the bare-word line.
    let other = added_id(&f.add_on("Upgrade cort on the NUC", &on_in_days(5)));
    let done = f
        .close(&other, CloseReason::Done, None, None, None, None)
        .unwrap();
    assert_eq!(
        remind_store::render_lean("close", &done),
        format!("closed {other} done\n")
    );
}

#[test]
fn lost_response_reports_outcome_unknown() {
    let f = Fixture::new();
    // An empty database makes the first read three posts; provision so the numbers below hold.
    f.list(ListFilter::All);
    // Post 1 reads the events, post 2 is the insert, post 3 the read-back: the insert is
    // forwarded (so it commits) and then both answers are lost.
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    let err = f
        .add_args(args("NUC boot auto-recovery", &on_in_days(3)))
        .unwrap_err();
    match err {
        LedgerError::OutcomeUnknown { id, .. } => {
            assert_eq!(id.len(), 16);
            assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    // The write landed; only the answers were lost.
    assert_eq!(f.rows(), 1);
    assert_eq!(
        f.list(ListFilter::Open)["reminders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn lost_response_read_back_found_is_ok() {
    let f = Fixture::new();
    f.list(ListFilter::All);
    // Post 1 reads the events, post 2 is the insert: forwarded (so it commits), then the
    // answer is lost; the read-back finds the id and the add reports success.
    f.arm(2, Action::ForwardThenTimeout);
    let out = f
        .add_args(args("NUC boot auto-recovery", &on_in_days(3)))
        .unwrap();
    assert_eq!(out["outcome"], "added", "{out}");
    assert_eq!(f.rows(), 1);
    let rows = f.query("SELECT id FROM project_reminders").unwrap();
    assert_eq!(rows[0][0]["value"], out["reminder"]["id"], "{out}");
}

#[test]
fn lost_response_read_back_absent_is_not_recorded() {
    let f = Fixture::new();
    f.list(ListFilter::All);
    // Post 1 reads the events, post 2 is the insert: it times out without landing, and the
    // read-back finds nothing.
    f.arm(2, Action::TimeoutOnly);
    let err = f
        .add_args(args("NUC boot auto-recovery", &on_in_days(3)))
        .unwrap_err();
    match err {
        LedgerError::NotRecorded { .. } => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.rows(), 0);
}

#[test]
fn defer_past_refused() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    let before = f.rows();
    let posts = f.posts();
    let err = message(f.defer(&id, &on_in_days(-5), None, None).unwrap_err());
    assert!(err.starts_with("remind_date_past"), "{err}");
    assert_eq!(f.rows(), before);
    // Refused before the read, exactly as `add` refuses the past.
    assert_eq!(f.posts(), posts);
}

#[test]
fn force_writes_past_exists() {
    let f = Fixture::new();
    let on = on_in_days(6);
    let first = added_id(&f.add_on("Reboot the NUC", &on));
    let mut a = args("reboot NUC", &on);
    a.force = true;
    let second = added_id(&f.add_args(a).unwrap());
    assert_ne!(first, second);
    assert_eq!(f.rows(), 2);
}

#[test]
fn orphan_events_listed() {
    let f = Fixture::new();
    added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    f.insert_event(&json!({
        "id": "0rphan0000000000", "kind": "close", "reminder": "nope",
        "reason": "moot", "recorded_at": "1",
    }));
    let all = f.list(ListFilter::All);
    assert_eq!(all["reminders"].as_array().unwrap().len(), 1, "{all}");
    assert_eq!(all["orphan_events"][0]["id"], "0rphan0000000000", "{all}");
}

#[test]
fn fresh_database_lists_empty() {
    let f = Fixture::new();
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 0, "{listed}");
    assert!(listed["project_id"].is_string());
    assert!(listed.get("orphan_events").is_none());
    assert!(listed.get("events_total").is_none());
}

#[test]
fn list_match_searches_closed() {
    let f = Fixture::new();
    let nuc = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let upgrade = added_id(&f.add_on("Upgrade cort on the ThinkPad", &on_in_days(4)));
    f.close(&upgrade, CloseReason::Done, None, None, None, None)
        .unwrap();
    // The default list drops the closed one; --match searches every state.
    assert_eq!(
        f.list(ListFilter::Open)["reminders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let out =
        remind_store::list_with(f.root(), ListFilter::Open, None, Some("nuc"), &f.ledger).unwrap();
    let hits = out["reminders"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{out}");
    assert_eq!(hits[0]["id"], nuc.as_str());
    assert_eq!(hits[0]["match"], "all");
    let out = remind_store::list_with(
        f.root(),
        ListFilter::Closed,
        None,
        Some("thinkpad"),
        &f.ledger,
    )
    .unwrap();
    let hits = out["reminders"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{out}");
    assert_eq!(hits[0]["id"], upgrade.as_str());
    assert_eq!(hits[0]["state"], "closed");
    assert_eq!(hits[0]["match"], "all");
}

#[test]
fn lean_add_prints_id_on_offset() {
    let f = Fixture::new();
    let on = on_in_days(7);
    let out = f.add_args(args("NUC boot auto-recovery", &on)).unwrap();
    let id = added_id(&out);
    let line = remind_store::render_lean("add", &out);
    assert_eq!(line, format!("added {id} {} +08:00\n", &on[..10]), "{line}");
    // exists carries the earlier record's on and state.
    let exists = f.add_args(args("nuc boot auto recovery", &on)).unwrap();
    assert_eq!(exists["outcome"], "exists", "{exists}");
    let line = remind_store::render_lean("add", &exists);
    let fields: Vec<&str> = line.trim_end().split(' ').collect();
    assert_eq!(fields.len(), 4, "{line}");
    assert_eq!(fields[0], "exists");
    assert_eq!(fields[1], id.as_str());
    assert_eq!(fields[2], &on[..10]);
    assert!(!fields[3].is_empty());
}

#[test]
fn lean_list_has_no_empty_field() {
    let f = Fixture::new();
    let mut a = args("NUC boot auto-recovery", &on_in_days(3));
    a.blocks = Some("nuc-boot".into());
    f.add_args(a).unwrap();
    f.add_on("ThinkPad hotspot plan", &on_in_days(5));
    // A genuinely overdue row, seeded straight through the transport (`add` refuses the
    // past): 3 days ago, at any offset, is overdue on every read after this one.
    let now_ns = i128::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    f.insert_event(&json!({
        "id": "deadbeef0000000f", "kind": "add", "text": "Rotate the NUC log",
        "on": "2026-11-11", "utc_offset": "+00:00",
        "due_at": (now_ns - 3 * 86_400_000_000_000).to_string(),
        "lead": 1, "recorded_at": "1",
    }));
    let listed = f.list(ListFilter::Open);
    let lean = remind_store::render_lean("list", &listed);
    let lines: Vec<&str> = lean.lines().collect();
    assert_eq!(lines.len(), 3, "{lean}");
    let mut saw_dash = false;
    let mut saw_overdue = false;
    for line in &lines {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 7, "{line}");
        assert!(
            fields.iter().all(|field| !field.is_empty()),
            "empty field in {line:?}"
        );
        // Field 6 is the latest note (none here), field 7 the blocks.
        saw_dash |= fields[6] == "-";
        assert_eq!(fields[1], fields[1].trim(), "{line}");
        if fields[2] == "overdue" {
            saw_overdue = true;
            // The label is one field (overdue_3d): a space would split the row for `read`.
            assert_eq!(fields[3], "overdue_3d", "{lean}");
            assert!(!fields[3].contains(' '), "{lean}");
        }
    }
    assert!(saw_dash, "the blocks-less row must print -, got {lean}");
    assert!(saw_overdue, "the overdue row must be listed, got {lean}");
}

/// Moves every reminder event to `old`, as if they were filed before a repository rename.
fn move_events_to(f: &Fixture, old: &str) {
    f.query(&format!("UPDATE project_reminders SET project = '{old}'"))
        .unwrap();
}

/// Moves one reminder's events to `old`, leaving the others where they are (#34 r2: a race
/// test's far side must be the rows the event names second, not all of them).
fn move_event_to(f: &Fixture, id: &str, old: &str) {
    f.query(&format!(
        "UPDATE project_reminders SET project = '{old}' WHERE id = '{id}'"
    ))
    .unwrap();
}

fn alias_from(f: &Fixture, old: &str) -> Result<memory_store::AliasOutcome, LedgerError> {
    memory_store::alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger)
}

/// Another machine's plain connection to the same database: no faults, no bookkeeping.
struct Plain(Arc<SqliteTransport>);

impl Transport for Plain {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.0.post(url, body, headers)
    }
}

/// The other machine's racing write, shared with the transport that runs it: called with the
/// INSERT-carrying post's 1-based ordinal just before that post is forwarded (#34).
type RacingWrite = Arc<Mutex<Box<dyn FnMut(usize) + Send + Sync>>>;

/// Runs another machine's write just before each INSERT into the reminder table is forwarded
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
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("INSERT OR IGNORE INTO project_reminders") {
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

/// A ledger over the fixture's database whose every reminder INSERT is preceded by `write`,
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

/// The other machine's alias removal through the real remove path on a plain second Ledger
/// over the same database (#34): nothing has crossed the pair at the moment it runs, so it
/// unlinks.
fn remove_alias(
    inner: &Arc<SqliteTransport>,
    root: &Path,
    old: &'static str,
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
        memory_store::alias_remove_with(&root, AliasFrom::Project(old.into()), &second).unwrap();
    })
}

/// The #34 pair race with an unreadable follow-up (#34 r2): the removal lands just before
/// the INSERT-carrying post, and the first post after it -- the close id's read-back -- loses
/// its reply without running.
struct RacingLostFind {
    inner: Arc<SqliteTransport>,
    write: RacingWrite,
    inserts: Arc<Mutex<usize>>,
    failed: Mutex<bool>,
}

impl Transport for RacingLostFind {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("INSERT OR IGNORE INTO project_reminders") {
            let nth = {
                let mut inserts = self.inserts.lock().unwrap();
                *inserts += 1;
                *inserts
            };
            (self.write.lock().unwrap())(nth);
            return self.inner.post(url, body, headers);
        }
        if !*self.failed.lock().unwrap() && *self.inserts.lock().unwrap() >= 1 {
            *self.failed.lock().unwrap() = true;
            let transport = SqliteTransport::new().unwrap();
            transport.fail_next_status(504);
            return Err(transport.post(url, body, headers).unwrap_err());
        }
        self.inner.post(url, body, headers)
    }
}

/// The #34 race on one reminder verb: the add lives under the old project id, the alias is
/// removed between the verb's fold read and its INSERT, and the refusal must name
/// `reference_moved` with nothing written. Returns the fixture with the alias re-linked, so a
/// caller can assert the reminder still stands where it did. `run` gets the racing ledger,
/// the fixture's root and the seeded reminder's id.
fn race_refuses_reference_moved(
    run: impl FnOnce(&Ledger, &Path, &str) -> Result<Value, LedgerError>,
) -> Fixture {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let before = f.rows();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let err = message(run(&racing, f.root(), &id).unwrap_err());
    assert!(err.starts_with("reference_moved"), "{err}");
    assert!(err.contains("run it again"), "{err}");
    assert_eq!(f.rows(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        0,
        "the removal landed"
    );
    alias_from(&f, "old-repo").unwrap();
    f
}

/// #34: a close whose add lives under the old project id.
#[test]
fn close_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = race_refuses_reference_moved(|ledger, root, id| {
        remind_store::close_with(
            root,
            id,
            CloseReason::Moot,
            None,
            None,
            None,
            None,
            false,
            ledger,
            None,
        )
    });
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 1, "{listed}");
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34: the same race on a defer.
#[test]
fn defer_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = race_refuses_reference_moved(|ledger, root, id| {
        remind_store::defer_with(root, id, &on_in_days(10), None, None, false, ledger)
    });
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 1, "{listed}");
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34: the same race on an edit.
#[test]
fn edit_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = race_refuses_reference_moved(|ledger, root, id| {
        remind_store::edit_with(
            root,
            id,
            "NUC boot auto-recovery, revised",
            None,
            None,
            false,
            ledger,
        )
    });
    let listed = f.list(ListFilter::Open);
    assert_eq!(
        listed["reminders"][0]["text"], "NUC boot auto-recovery",
        "{listed}"
    );
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34: the same race on a duplicate's close, whose `--of` names the kept reminder. Only the
/// kept one moves to the old id (#34 r2): the closed reminder stays in reach, so a guard on
/// the primary id alone would let this through.
#[test]
fn duplicate_close_of_on_the_far_side_refuses_reference_moved() {
    let f = Fixture::new();
    let kept = added_id(&f.add_on("Rerun the flaky afk test", &on_in_days(4)));
    let dup = added_id(&f.add_on("Rerun the flaky afk test tomorrow", &on_in_days(3)));
    move_event_to(&f, &kept, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let before = f.rows();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let err = message(
        remind_store::close_with(
            f.root(),
            &dup,
            CloseReason::Duplicate,
            Some(kept),
            None,
            None,
            None,
            false,
            &racing,
            None,
        )
        .unwrap_err(),
    );
    assert!(err.starts_with("reference_moved"), "{err}");
    assert_eq!(f.rows(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    alias_from(&f, "old-repo").unwrap();
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 2, "{listed}");
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34: the same race on a superseded close, whose `--by` names the newer reminder. Only the
/// newer one moves to the old id (#34 r2): the reminder being closed stays in reach, so a
/// guard on the primary id alone would let this through.
#[test]
fn superseded_close_by_on_the_far_side_refuses_reference_moved() {
    let f = Fixture::new();
    let old_id = added_id(&f.add_on("Rerun the flaky afk test", &on_in_days(3)));
    let newer = added_id(&f.add_on("Rerun the flaky afk test after the fix", &on_in_days(5)));
    move_event_to(&f, &newer, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let before = f.rows();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let err = message(
        remind_store::close_with(
            f.root(),
            &old_id,
            CloseReason::Superseded,
            None,
            Some(newer),
            None,
            None,
            false,
            &racing,
            None,
        )
        .unwrap_err(),
    );
    assert!(err.starts_with("reference_moved"), "{err}");
    assert_eq!(f.rows(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    alias_from(&f, "old-repo").unwrap();
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 2, "{listed}");
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34: the same race on `add --supersedes`'s paired close. The add names nothing and lands;
/// the close's guard holds on the target reminder, now on the far side, so the pair settles
/// `AddedOnly`: the answer names the still-open target and the command that closes it, and
/// (#34 r2) says the project link changed -- the closing command cannot resolve both ids
/// until the link is back.
#[test]
fn add_supersedes_after_a_racing_alias_remove_lands_the_add_only() {
    let f = Fixture::new();
    let target = added_id(&f.add_on("Rerun the flaky afk test", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let before = f.rows();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let mut a = args("Rerun the flaky afk test after the fix", &on_in_days(5));
    a.supersedes = Some(target.clone());
    let out = remind_store::add_with(f.root(), a, &racing).unwrap();
    assert_eq!(out["outcome"], "added", "{out}");
    assert_eq!(out["superseded_close_failed"], true, "{out}");
    assert_eq!(f.rows(), before + 1, "the add landed, the close did not");
    assert_eq!(*inserts.lock().unwrap(), 1);
    let message = out["message"].as_str().unwrap();
    assert!(message.contains("project link changed"), "{message}");
    assert!(message.contains("cort memory alias add"), "{message}");
    assert!(
        message.contains("closing command works once it is back"),
        "{message}"
    );
    alias_from(&f, "old-repo").unwrap();
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 2, "{listed}");
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

/// #34 r2: the pair race with an unreadable close-id read-back. The zero count proves the
/// close is not in the database, but the reason cannot be read, so the answer is
/// `AddedOnlyCloseUnknown` -- the add landed, the close's landing could not be read -- never
/// a plain `AddedOnly` claiming to know.
#[test]
fn add_supersedes_raced_close_with_unreadable_read_back_is_close_unknown() {
    let f = Fixture::new();
    let target = added_id(&f.add_on("Rerun the flaky afk test", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let before = f.rows();
    let racing = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(RacingLostFind {
            inner: f.inner.clone(),
            write: Arc::new(Mutex::new(remove_alias(&f.inner, f.root(), "old-repo"))),
            inserts: Arc::new(Mutex::new(0)),
            failed: Mutex::new(false),
        }),
    )
    .unwrap();
    let mut a = args("Rerun the flaky afk test after the fix", &on_in_days(5));
    a.supersedes = Some(target.clone());
    let out = remind_store::add_with(f.root(), a, &racing).unwrap();
    assert_eq!(out["outcome"], "added", "{out}");
    assert_eq!(out["superseded_close_failed"], true, "{out}");
    assert_eq!(out["superseded_close_unknown"], true, "{out}");
    let message = out["message"].as_str().unwrap();
    assert!(message.contains("could not be read back"), "{message}");
    assert_eq!(f.rows(), before + 1, "the add landed, the close did not");
}

/// #34 r2: a reference_moved refusal must not leave the local snapshot holding the fold from
/// before the removal -- the prompt hook would keep surfacing a reminder that left this
/// project. The snapshot is settled from a fresh read of the component instead.
#[test]
fn a_reference_moved_refusal_refreshes_the_local_snapshot() {
    let f = Fixture::with_origin("snap-race-single");
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let (racing, _) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let err = message(
        remind_store::close_with(
            f.root(),
            &id,
            CloseReason::Moot,
            None,
            None,
            None,
            None,
            false,
            &racing,
            None,
        )
        .unwrap_err(),
    );
    assert!(err.starts_with("reference_moved"), "{err}");
    let ids = snapshot_ids(&f);
    assert!(
        !ids.contains(&id),
        "the snapshot still carries {id}: {ids:?}"
    );
}

/// #34 r2: the raced `add --supersedes` settles its snapshot the same way -- the new add
/// stays (it landed under this project), the far-side target does not.
#[test]
fn a_raced_add_supersedes_refreshes_the_local_snapshot() {
    let f = Fixture::with_origin("snap-race-pair");
    let target = added_id(&f.add_on("Rerun the flaky afk test", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let (racing, _) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let mut a = args("Rerun the flaky afk test after the fix", &on_in_days(5));
    a.supersedes = Some(target.clone());
    let out = remind_store::add_with(f.root(), a, &racing).unwrap();
    assert_eq!(out["superseded_close_failed"], true, "{out}");
    let ids = snapshot_ids(&f);
    assert!(
        !ids.contains(&target),
        "the snapshot still carries {target}: {ids:?}"
    );
    assert_eq!(ids, vec![added_id(&out)], "{out}");
}

#[test]
fn reminders_only_old_id_accepts_alias_add() {
    let f = Fixture::new();
    added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-reminders-only");
    let linked = alias_from(&f, "old-reminders-only").unwrap();
    assert_eq!(linked.outcome, "linked");
    // The old id's reminders are read through the alias under the current one.
    assert_eq!(
        f.list(ListFilter::Open)["reminders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let empty = Fixture::new();
    let refused = message(alias_from(&empty, "nothing-here").unwrap_err());
    assert!(
        refused.contains("no memory, question or reminder rows"),
        "{refused}"
    );
}

#[test]
fn alias_remove_across_defer_is_alias_in_use() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    // The defer lands under the current id while its add lives under the old one.
    f.defer(&id, &on_in_days(10), None, None).unwrap();
    let refused = message(
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old-repo".into()), &f.ledger)
            .unwrap_err(),
    );
    assert!(refused.starts_with("alias_in_use"), "{refused}");
    assert!(refused.contains(&id), "{refused}");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
}

#[test]
fn existing_orphan_does_not_block_alias_remove() {
    let f = Fixture::new();
    added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    // A defer and a duplicate close whose `reminder`/`of` ids no component holds at all --
    // orphans an older cort already split off. They name nothing the split could separate,
    // so the removal goes through; only an id present on the other side counts.
    let on = on_in_days(9);
    let due_at = cort::remind::parse_on(&on).unwrap().due_at.to_string();
    f.insert_event(&json!({
        "id": "d1fe000000000001", "kind": "defer", "reminder": "gone0000000000ff",
        "on": &on[..10], "utc_offset": "+08:00", "due_at": due_at, "recorded_at": "5",
    }));
    f.insert_event(&json!({
        "id": "c105e000000000002", "kind": "close", "reminder": "gone0000000000ff",
        "reason": "duplicate", "of": "l0st00000000000f", "recorded_at": "6",
    }));
    let removed =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old-repo".into()), &f.ledger)
            .unwrap();
    assert_eq!(removed.outcome, "removed");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        0
    );
}

#[test]
fn listed_under_new_id_after_alias() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    move_events_to(&f, "old-repo");
    alias_from(&f, "old-repo").unwrap();
    let moved = on_in_days(17);
    let out = f.defer(&id[..8], &moved, None, None).unwrap();
    assert_eq!(out["outcome"], "deferred", "{out}");
    let listed = f.list(ListFilter::All);
    assert_eq!(listed["reminders"][0]["id"], id.as_str(), "{listed}");
    assert_eq!(
        listed["reminders"][0]["on"],
        json!(&moved[..10]),
        "{listed}"
    );
    assert!(listed.get("orphan_events").is_none(), "{listed}");
}

fn snapshot_ids(f: &Fixture) -> Vec<String> {
    let project = memory_store::project(f.root()).unwrap();
    let snap = cort::remind_snapshot::read_snapshot(snapshot_dir(), &project)
        .expect("a snapshot after a successful read");
    snap.events.iter().map(|e| e.id.clone()).collect()
}

fn snapshot_file(f: &Fixture) -> std::path::PathBuf {
    let project = memory_store::project(f.root()).unwrap();
    snapshot_dir().join(format!("remind-snapshot/{project}.json"))
}

#[test]
fn remind_list_and_close_refresh_snapshot() {
    let f = Fixture::with_origin("snap-list-close");
    // A list of an empty component writes an empty snapshot rather than skipping it.
    f.list(ListFilter::Open);
    assert!(snapshot_ids(&f).is_empty());
    let a = added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    assert_eq!(snapshot_ids(&f), vec![a.clone()]);
    let b = added_id(&f.add_on("ThinkPad hotspot plan", &on_in_days(10)));
    let mut ids = snapshot_ids(&f);
    ids.sort();
    let mut want = vec![a.clone(), b.clone()];
    want.sort();
    assert_eq!(ids, want);
    // An event from another writer shows up on the next list: insert it straight through the
    // transport, then list.
    let c = "c0c0c0c0c0c0c0c0";
    let ns = |days: i64| {
        (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i128
            + i128::from(days) * 86_400_000_000_000)
            .to_string()
    };
    f.insert_event(
        &json!({"id": c, "kind": "add", "text": "Rotate the Turso token",
        "on": "2030-01-01", "utc_offset": "+00:00", "due_at": ns(30), "lead": 1,
        "recorded_at": ns(0)}),
    );
    assert_eq!(snapshot_ids(&f).len(), 2);
    f.list(ListFilter::Closed);
    assert!(snapshot_ids(&f).contains(&c.to_string()));
    // A close drops the closed reminder with its events; a defer keeps add and defer.
    f.close(&a, CloseReason::Done, None, None, None, None)
        .unwrap();
    let ids = snapshot_ids(&f);
    assert!(!ids.contains(&a), "{ids:?}");
    assert!(ids.contains(&b) && ids.contains(&c.to_string()), "{ids:?}");
    f.defer(&b, &on_in_days(12), None, None).unwrap();
    let ids = snapshot_ids(&f);
    assert_eq!(ids.len(), 3, "{ids:?}");
    // An `exists` answer refreshes it too, and a refusal before the read writes nothing.
    let before = std::fs::read(snapshot_file(&f)).unwrap();
    let out = f
        .add_args(args("ThinkPad hotspot plan", &on_in_days(12)))
        .unwrap();
    assert_eq!(out["outcome"], "exists", "{out}");
    assert_ne!(std::fs::read(snapshot_file(&f)).unwrap(), before);
    let before = std::fs::read(snapshot_file(&f)).unwrap();
    assert!(f.add_args(args("Too late", "2001-01-01")).is_err());
    assert_eq!(std::fs::read(snapshot_file(&f)).unwrap(), before);
}

#[test]
fn outcome_unknown_leaves_snapshot() {
    let f = Fixture::with_origin("snap-unknown");
    added_id(&f.add_on("NUC boot auto-recovery", &on_in_days(3)));
    let before = std::fs::read(snapshot_file(&f)).unwrap();
    // Post 1 reads the events, post 2 is the insert, post 3 the read-back: the insert lands and
    // both answers are lost, so the outcome is unknown.
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    let err = f
        .add_args(args("ThinkPad hotspot plan", &on_in_days(10)))
        .unwrap_err();
    assert!(matches!(err, LedgerError::OutcomeUnknown { .. }), "{err:?}");
    assert_eq!(f.rows(), 2);
    assert_eq!(std::fs::read(snapshot_file(&f)).unwrap(), before);
}

fn tables(f: &Fixture) -> usize {
    f.query("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'project_%'")
        .unwrap()
        .len()
}

fn sent_a_create(f: &Fixture) -> bool {
    let control = f.control.lock().unwrap();
    control.bodies.iter().any(|body| body.contains("CREATE"))
}

#[test]
fn a_new_database_answers_empty_and_later_reads_send_no_create() {
    let f = Fixture::new();
    assert_eq!(tables(&f), 0);
    let listed = f.list(ListFilter::All);
    assert_eq!(listed["reminders"], json!([]), "{listed}");
    assert_eq!(tables(&f), 9);
    f.control.lock().unwrap().bodies.clear();
    f.list(ListFilter::All);
    assert!(!f.control.lock().unwrap().bodies.is_empty());
    assert!(!sent_a_create(&f));
}

/// `YYYY-MM-DDTHH:MM+00:00` for the minute `minutes` from now.
fn on_in_minutes(minutes: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let at = now + minutes * 60;
    let date = on_in_days(at.div_euclid(86_400) - now.div_euclid(86_400));
    let secs = at.rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}+00:00",
        &date[..10],
        secs / 3600,
        secs % 3600 / 60
    )
}

fn add_no_lead(f: &Fixture, text: &str, on: &str) -> Value {
    let mut a = args(text, on);
    a.lead = None;
    f.add_args(a).unwrap()
}

fn stored(f: &Fixture, id: &str) -> Value {
    let rows = f
        .query(&format!(
            "SELECT body FROM project_reminders WHERE id = '{id}'"
        ))
        .unwrap();
    serde_json::from_str(rows[0][0]["value"].as_str().unwrap()).unwrap()
}

#[test]
fn omitted_lead_is_resolved_and_stored() {
    let f = Fixture::new();
    let date = added_id(&add_no_lead(&f, "dated task", &on_in_days(9)));
    let timed = added_id(&add_no_lead(&f, "evening chore", &on_in_minutes(600)));
    let mut a = args("explicit early warning", &on_in_minutes(700));
    a.lead = Some(2);
    let explicit = added_id(&f.add_args(a).unwrap());
    let mut a = args("zero for holiday", &on_in_days(9));
    a.lead = Some(0);
    let zero = added_id(&f.add_args(a).unwrap());
    for (id, lead) in [(date, 1), (timed, 0), (explicit, 2), (zero, 0)] {
        assert_eq!(stored(&f, &id)["lead"], lead, "{id}");
    }
}

#[test]
fn timed_add_stores_at_and_replies_with_it() {
    let f = Fixture::new();
    let on = on_in_minutes(600);
    let out = add_no_lead(&f, "power off the NUC", &on);
    let id = added_id(&out);
    let r = &out["reminder"];
    assert_eq!(r["on"], json!(&on[..10]), "{out}");
    assert_eq!(r["at"], json!(&on[11..16]), "{out}");
    assert_eq!(r["utc_offset"], "+00:00");
    assert_eq!(r["state"], "scheduled");
    assert_eq!(r["label"], "in 10h");
    let due_at = cort::remind::parse_on(&on).unwrap().due_at.to_string();
    assert_eq!(r["due_at"], json!(due_at));
    let body = stored(&f, &id);
    assert_eq!(body["on"], json!(&on[..10]), "{body}");
    assert_eq!(body["at"], json!(&on[11..16]), "{body}");
    assert_eq!(body["due_at"], json!(due_at));
    // A date reminder has no `at`, stored or shown.
    let date = add_no_lead(&f, "dated task", &on_in_days(9));
    assert!(date["reminder"].get("at").is_none(), "{date}");
    assert!(stored(&f, &added_id(&date)).get("at").is_none());
    // The fold reads both back from the database.
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"][0]["at"], json!(&on[11..16]), "{listed}");
    assert!(listed["reminders"][1].get("at").is_none(), "{listed}");
}

#[test]
fn timed_past_refused_before_network() {
    let f = Fixture::new();
    // Two hours ago: a date would still be accepted today.
    let on = on_in_minutes(-120);
    let err = message(f.add_args(args("Too late", &on)).unwrap_err());
    assert_eq!(err, "remind_date_past");
    let err = message(f.defer("0011223344556677", &on, None, None).unwrap_err());
    assert_eq!(err, "remind_date_past");
    assert_eq!((f.rows(), f.posts()), (0, 0));
}

#[test]
fn defer_writes_the_lead_of_its_kind() {
    let f = Fixture::new();
    let defer = |id: &str, on: &str| {
        let out = f.defer(id, on, None, None).unwrap();
        let one =
            remind_store::list_with(f.root(), ListFilter::Open, Some(id), None, &f.ledger).unwrap();
        let r = &one["reminders"][0];
        assert_eq!(out["reminder"]["lead"], r["lead"], "{out} {one}");
        assert_eq!(out["reminder"]["at"], r["at"], "{out} {one}");
        let event = r["events"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(event["kind"], "defer");
        assert_eq!(event["lead"], r["lead"], "{event}");
        (event["lead"].as_u64().unwrap(), event["at"].clone())
    };
    let mut a = args("dated task", &on_in_days(9));
    a.lead = Some(5);
    let id = added_id(&f.add_args(a).unwrap());
    // Same kind keeps the current lead, through any number of defers.
    assert_eq!(defer(&id, &on_in_days(10)), (5, Value::Null));
    assert_eq!(defer(&id, &on_in_days(11)), (5, Value::Null));
    // A changed kind takes the new kind's default, and that is then the current lead.
    let timed = on_in_minutes(3 * 1440);
    assert_eq!(defer(&id, &timed), (0, json!(&timed[11..16])));
    let timed = on_in_minutes(4 * 1440);
    assert_eq!(defer(&id, &timed), (0, json!(&timed[11..16])));
    assert_eq!(defer(&id, &on_in_days(12)), (1, Value::Null));
    // A timed reminder with an explicit lead keeps it when deferred to another time.
    let mut a = args("evening chore", &on_in_minutes(600));
    a.lead = Some(3);
    let id = added_id(&f.add_args(a).unwrap());
    let timed = on_in_minutes(2 * 1440);
    assert_eq!(defer(&id, &timed), (3, json!(&timed[11..16])));
}

#[test]
fn lean_timed_records_print_a_form_on_accepts() {
    let f = Fixture::new();
    let on = on_in_minutes(600);
    let out = add_no_lead(&f, "power off the NUC", &on);
    let id = added_id(&out);
    // Same four fields as a date; the second one now carries the time and offset.
    let line = remind_store::render_lean("add", &out);
    assert_eq!(line, format!("added {id} {on} +00:00\n"));
    let exists = add_no_lead(&f, "power off the NUC", &on);
    assert_eq!(
        remind_store::render_lean("add", &exists),
        format!("exists {id} {on} scheduled\n")
    );
    let moved = on_in_minutes(660);
    let out = f.defer(&id, &moved, None, None).unwrap();
    assert_eq!(
        remind_store::render_lean("defer", &out),
        format!("deferred {id} {moved} +00:00\n")
    );
    let date = on_in_days(9);
    f.add_on("dated task", &date);
    let lean = remind_store::render_lean("list", &f.list(ListFilter::Open));
    let rows: Vec<Vec<&str>> = lean.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), 2, "{lean}");
    assert!(
        rows.iter()
            .all(|r| r.len() == 7 && r.iter().all(|field| !field.is_empty())),
        "{lean}"
    );
    assert_eq!(rows[0][1], moved);
    assert_eq!(rows[0][3], "in_11h");
    assert_eq!(rows[1][1], &date[..10]);
    cort::remind::parse_on(rows[0][1]).unwrap();
}

/// Issue #14 (item 6): `show` renders byte-identically to `list <id>` in lean (and
/// the payload is the same one-reminder history, by construction in `cmd_remind`).
#[test]
fn show_renders_identically_to_list_for_one_reminder() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&id), None, &f.ledger).unwrap();
    assert_eq!(
        remind_store::render_lean("show", &one),
        remind_store::render_lean("list", &one)
    );
    assert_eq!(one["reminders"][0]["id"], id.as_str(), "{one}");
    assert!(one["reminders"][0].get("events").is_some(), "{one}");
}

/// Issue #14 (item 1): a dry-run add runs the exists/similar read and writes nothing;
/// its payload names the event that would have been written.
#[test]
fn dry_run_add_writes_nothing_and_reports_would_write() {
    let f = Fixture::new();
    let on = on_in_days(5);
    let first = added_id(&f.add_on("Reboot the NUC", &on));
    let before = f.rows();
    // A new task on another day: the dry run names its add event and still finds the
    // similar reminder the real add would report.
    let mut a = args("reboot NUC", &on_in_days(12));
    a.dry_run = true;
    let out = f.add_args(a).unwrap();
    assert_eq!(out["dry_run"], true, "{out}");
    assert_eq!(out["would_write"]["kind"], "add", "{out}");
    assert_eq!(out["would_write"]["text"], "reboot NUC", "{out}");
    assert_eq!(out["similar"][0]["id"], first.as_str(), "{out}");
    assert_eq!(f.rows(), before);
    // The lean dry-run is one `dry-run:` line carrying the similar tail.
    let lean = remind_store::render_lean("add", &out);
    assert!(lean.starts_with("dry-run: add "), "{lean}");
    assert_eq!(lean.lines().count(), 1, "{lean}");
    assert!(lean.contains(&format!("similar={}", &first[..8])), "{lean}");
    // An exact exists still answers exists, with nothing to write.
    let mut a = args("reboot NUC", &on);
    a.dry_run = true;
    let out = f.add_args(a).unwrap();
    assert_eq!(out["dry_run"], true, "{out}");
    assert_eq!(out["outcome"], "exists", "{out}");
    assert_eq!(out["would_write"], Value::Null, "{out}");
    assert_eq!(f.rows(), before);
    let lean = remind_store::render_lean("add", &out);
    assert!(lean.starts_with("dry-run: exists "), "{lean}");
}

/// Issue #14 (item 1): dry-run defer and close run every check (unknown id, closed,
/// the --of/--by pairing) and write nothing.
#[test]
fn dry_run_defer_and_close_write_nothing_and_still_refuse() {
    let f = Fixture::new();
    let on = on_in_days(4);
    let id = added_id(&f.add_on("Reboot the NUC", &on));
    let before = f.rows();
    let out = f
        .defer_dry(&id, &on_in_days(9), Some("later".into()))
        .unwrap();
    assert_eq!(out["dry_run"], true, "{out}");
    assert_eq!(out["would_write"]["kind"], "defer", "{out}");
    assert_eq!(out["would_write"]["reminder"], id.as_str(), "{out}");
    assert_eq!(f.rows(), before);
    let listed = f.list(ListFilter::Open);
    assert_eq!(listed["reminders"][0]["on"], json!(&on[..10]), "{listed}");
    let out = f
        .close_dry(&id, CloseReason::Done, None, None, Some("done?".into()))
        .unwrap();
    assert_eq!(out["would_write"]["kind"], "close", "{out}");
    assert_eq!(out["would_write"]["reason"], "done", "{out}");
    assert_eq!(f.rows(), before);
    assert_ne!(f.list(ListFilter::Open)["reminders"][0]["state"], "closed");
    // The refusals of the real commands fire identically under a dry run.
    let err = message(
        f.defer_dry("ffffffffffffffff", &on_in_days(9), None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_not_found"), "{err}");
    let err = message(f.defer_dry(&id, &on_in_days(-2), None).unwrap_err());
    assert!(err.starts_with("remind_date_past"), "{err}");
    let err = message(
        f.close_dry(&id, CloseReason::Duplicate, None, None, None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_of_required"), "{err}");
    f.close(&id, CloseReason::Done, None, None, None, None)
        .unwrap();
    let err = message(f.defer_dry(&id, &on_in_days(9), None).unwrap_err());
    assert!(err.starts_with("remind_closed"), "{err}");
    let err = message(
        f.close_dry(&id, CloseReason::Moot, None, None, None)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_closed"), "{err}");
    // Only the real close landed.
    assert_eq!(f.rows(), before + 1);
}

/// Issue #14 (item 3): `edit` changes the current text everywhere a reader looks,
/// keeps the replaced texts in `list <id>`'s history, and is refused once closed.
#[test]
fn edit_changes_text_and_history_shows_the_previous_text() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    // Dry first: nothing changes.
    let dry = f
        .edit(
            &id,
            "Reboot the NUC after the move",
            Some("moved".into()),
            true,
        )
        .unwrap();
    assert_eq!(dry["dry_run"], true, "{dry}");
    assert_eq!(dry["would_write"]["kind"], "edit", "{dry}");
    assert_eq!(
        f.list(ListFilter::Open)["reminders"][0]["text"],
        "Reboot the NUC"
    );
    let out = f
        .edit(
            &id,
            "Reboot the NUC after the move",
            Some("moved".into()),
            false,
        )
        .unwrap();
    assert_eq!(out["outcome"], "edited", "{out}");
    assert_eq!(
        out["reminder"]["text"], "Reboot the NUC after the move",
        "{out}"
    );
    // The edit's note is the latest note, shown under the text in list JSON.
    assert_eq!(out["reminder"]["note"], "moved", "{out}");
    // A second edit replaces the first as the current text.
    f.edit(&id, "Reboot the NUC next month", None, false)
        .unwrap();
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&id), None, &f.ledger).unwrap();
    let r = &one["reminders"][0];
    assert_eq!(r["text"], "Reboot the NUC next month", "{one}");
    let events = r["events"].as_array().unwrap();
    let edits: Vec<&Value> = events.iter().filter(|e| e["kind"] == "edit").collect();
    assert_eq!(edits.len(), 2, "{events:?}");
    assert_eq!(edits[0]["previous_text"], "Reboot the NUC", "{edits:?}");
    assert_eq!(
        edits[1]["previous_text"], "Reboot the NUC after the move",
        "{edits:?}"
    );
    assert_eq!(edits[0]["note"], "moved", "{edits:?}");
    // Lean: edited carries the id, on and offset like defer.
    let listed = f.list(ListFilter::Open);
    let first = &listed["reminders"][0];
    assert_eq!(first["note"], "moved", "{listed}");
    let lean = remind_store::render_lean("list", &listed);
    let fields: Vec<&str> = lean.trim_end().split('\t').collect();
    assert_eq!(fields.len(), 7, "{lean}");
    assert_eq!(fields[4], "Reboot the NUC next month", "{lean}");
    assert_eq!(fields[5], "moved", "{lean}");
    // Closed reminders refuse edits; a too-long text is the structured refusal.
    f.close(&id, CloseReason::Done, None, None, None, None)
        .unwrap();
    let err = message(f.edit(&id, "anything", None, false).unwrap_err());
    assert!(err.starts_with("remind_closed"), "{err}");
    let id2 = added_id(&f.add_on("Second task", &on_in_days(6)));
    match f.edit(&id2, &"x".repeat(601), None, false).unwrap_err() {
        LedgerError::TooLong {
            argument,
            length,
            limit,
        } => assert_eq!((argument.as_str(), length, limit), ("--text", 601, 600)),
        other => panic!("expected TooLong, got {other:?}"),
    }
}

/// Issue #14 (items 1+3): `note rm` retracts by the position `list <id>` shows, the
/// fold and every reader hide the note, the numbering never moves, and a missing or
/// already retracted note is refused without a write.
#[test]
fn note_rm_retracts_by_position_and_the_readers_hide_it() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    // No notes yet: any position is missing.
    let err = message(f.note_rm(&id, 1, false).unwrap_err());
    assert!(err.starts_with("remind_note_missing"), "{err}");
    f.defer(&id, &on_in_days(8), Some("first note".into()), None)
        .unwrap();
    f.defer(&id, &on_in_days(9), Some("second note".into()), None)
        .unwrap();
    let before = f.rows();
    // Dry run: names the retract event, writes nothing.
    let dry = f.note_rm(&id, 2, true).unwrap();
    assert_eq!(dry["would_write"]["kind"], "note_retract", "{dry}");
    assert_eq!(dry["would_write"]["retract_note"], 2, "{dry}");
    assert_eq!(f.rows(), before);
    let out = f.note_rm(&id, 2, false).unwrap();
    assert_eq!(out["outcome"], "note_retracted", "{out}");
    assert_eq!(out["retracted_note_n"], 2, "{out}");
    assert_eq!(f.rows(), before + 1);
    // The latest note falls back to the unretracted first one, everywhere.
    assert_eq!(out["reminder"]["note"], "first note", "{out}");
    let lean = remind_store::render_lean("note-rm", &out);
    assert_eq!(lean, format!("note_retracted {id} 2\n"), "{lean}");
    let listed = f.list(ListFilter::Open);
    let lean_list = remind_store::render_lean("list", &listed);
    let fields: Vec<&str> = lean_list.trim_end().split('\t').collect();
    assert_eq!(fields[5], "first note", "{listed}");
    // --match no longer finds the retracted note's words.
    let out = remind_store::list_with(f.root(), ListFilter::Open, None, Some("second"), &f.ledger)
        .unwrap();
    assert_eq!(out["reminders"].as_array().unwrap().len(), 0, "{out}");
    // Positions never move: note 2 is still the (retracted) second note, so asking
    // again refuses instead of retracting the first.
    let err = message(f.note_rm(&id, 2, false).unwrap_err());
    assert!(err.starts_with("remind_note_retracted"), "{err}");
    let err = message(f.note_rm(&id, 3, false).unwrap_err());
    assert!(err.starts_with("remind_note_missing"), "{err}");
    assert_eq!(f.rows(), before + 1);
    // `list <id>` numbers both notes and flags the retracted one.
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&id), None, &f.ledger).unwrap();
    let notes = one["reminders"][0]["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 2, "{one}");
    assert_eq!(notes[0]["n"], 1, "{notes:?}");
    assert_eq!(notes[0]["retracted"], false, "{notes:?}");
    assert_eq!(notes[1]["n"], 2, "{notes:?}");
    assert_eq!(notes[1]["retracted"], true, "{notes:?}");
    // Retracting the last visible note leaves no latest note to show.
    f.note_rm(&id, 1, false).unwrap();
    let listed = f.list(ListFilter::Open);
    assert!(listed["reminders"][0].get("note").is_none(), "{listed}");
}

/// Issue #14 (item 7): `add --supersedes` files the new reminder and closes the old
/// one as superseded, both inserts in one pipeline request.
#[test]
fn add_supersedes_writes_both_events_in_one_pipeline() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    f.control.lock().unwrap().bodies.clear();
    let posts = f.posts();
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old[..8].to_string());
    let out = f.add_args(a).unwrap();
    let new = added_id(&out);
    assert_eq!(out["superseded"], old.as_str(), "{out}");
    // One read post plus one write post; the write post carries both inserts.
    assert_eq!(f.posts() - posts, 2, "posts: {}", f.posts());
    let bodies = f.control.lock().unwrap().bodies.clone();
    let write_body = bodies.last().unwrap();
    assert_eq!(write_body.matches("INSERT").count(), 2, "{write_body}");
    assert!(write_body.contains(&new), "{write_body}");
    assert!(write_body.contains(&old), "{write_body}");
    // The old reminder stands closed as superseded by the new one.
    let closed = f.list(ListFilter::Closed);
    assert_eq!(closed["reminders"][0]["id"], old.as_str(), "{closed}");
    assert_eq!(
        closed["reminders"][0]["label"],
        format!("superseded by {}", &new[..8])
    );
    assert_eq!(closed["reminders"][0]["close"]["by"], new.as_str());
    let lean = remind_store::render_lean("add", &out);
    assert!(
        lean.contains(&format!("superseded={}", &old[..8])),
        "{lean}"
    );
}

/// Issue #14 (item 7): when the superseded close does not land, the reply reports the
/// new id, says the old one is still open, and carries the exact close command.
#[test]
fn add_supersedes_reports_the_still_open_old_reminder_when_the_close_is_lost() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    // Post 1 reads, post 2 is the paired write: only its first statement lands.
    f.arm(2, Action::ForwardFirstThenTimeout);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let out = f.add_args(a).unwrap();
    let new = added_id(&out);
    assert_eq!(out["superseded_close_failed"], true, "{out}");
    let command = format!("cort remind close {old} --reason superseded --by {new}");
    assert_eq!(out["close_command"], command.as_str(), "{out}");
    assert!(out["message"].as_str().unwrap().contains(&old), "{out}");
    assert_eq!(f.rows(), 2);
    // The old reminder is indeed still open; the new one is filed.
    let open = f.list(ListFilter::Open);
    let ids: Vec<&str> = open["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&old.as_str()) && ids.contains(&new.as_str()),
        "{open}"
    );
    let lean = remind_store::render_lean("add", &out);
    assert!(lean.contains(&command), "{lean}");
}

/// Issue #14 (item 7): `--supersedes` validates both sides before writing -- an
/// unknown target and a closed one are refused, and a dry run writes neither event.
#[test]
fn add_supersedes_refuses_unknown_and_closed_and_dry_runs_clean() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let before = f.rows();
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some("ffffffffffffffff".into());
    let err = message(f.add_args(a).unwrap_err());
    assert!(err.starts_with("remind_not_found"), "{err}");
    assert_eq!(f.rows(), before);
    // Dry run over a valid target: both events named, nothing written, old still open.
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    a.dry_run = true;
    let out = f.add_args(a).unwrap();
    assert_eq!(out["dry_run"], true, "{out}");
    let would = out["would_write"].as_array().unwrap();
    assert_eq!(would.len(), 2, "{out}");
    assert_eq!(would[0]["kind"], "add", "{out}");
    assert_eq!(would[1]["kind"], "close", "{out}");
    assert_eq!(would[1]["reason"], "superseded", "{out}");
    assert_eq!(would[1]["reminder"], old.as_str(), "{out}");
    assert_eq!(would[1]["by"], would[0]["id"], "{out}");
    assert_eq!(f.rows(), before);
    let lean = remind_store::render_lean("add", &out);
    assert!(lean.starts_with("dry-run: add "), "{lean}");
    assert!(lean.contains(&format!("supersedes {old}")), "{lean}");
    // Once closed, the target refuses a superseding add outright (dry or not).
    f.close(&old, CloseReason::Done, None, None, None, None)
        .unwrap();
    let mid = f.rows();
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let err = message(f.add_args(a).unwrap_err());
    assert!(err.starts_with("remind_closed"), "{err}");
    assert_eq!(f.rows(), mid);
}

/// Round 2 item 1: a pipeline is not a transaction. The second statement's ordinary
/// SQLITE_BUSY error must settle by reading both ids back -- the add landed, so the
/// reply reports it (with the still-open old reminder), never `NotRecorded`.
#[test]
fn add_supersedes_second_statement_busy_settles_by_reading_the_add_back() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    // Post 1 reads, post 2 is the paired write: its first statement lands and the
    // second answers SQLITE_BUSY.
    f.arm(2, Action::ForwardFirstThenBusy);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let out = f.add_args(a).unwrap();
    let new = added_id(&out);
    assert_eq!(out["superseded_close_failed"], true, "{out}");
    assert_eq!(
        out["close_command"],
        format!("cort remind close {old} --reason superseded --by {new}"),
        "{out}"
    );
    assert_eq!(f.rows(), 2);
    let open = f.list(ListFilter::Open);
    let ids: Vec<&str> = open["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&old.as_str()) && ids.contains(&new.as_str()),
        "{open}"
    );
}

/// Round 2 item 2: the add is read first. When it is there but the close read fails,
/// the reply still reports the new id, says the old reminder may still be open, and
/// prints the exact close command -- it does not lose the new id to `OutcomeUnknown`.
#[test]
fn add_supersedes_failed_close_read_reports_added_only_with_unknown_close() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    // Post 1 reads, post 2 is the paired write (first statement lands, answer lost),
    // post 3 is the settle's add read, post 4 its close read -- lost without landing.
    f.arm(2, Action::ForwardFirstThenTimeout);
    f.arm(4, Action::TimeoutOnly);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let out = f.add_args(a).unwrap();
    let new = added_id(&out);
    assert_eq!(out["superseded_close_unknown"], true, "{out}");
    assert_eq!(
        out["close_command"],
        format!("cort remind close {old} --reason superseded --by {new}"),
        "{out}"
    );
    let message = out["message"].as_str().unwrap();
    assert!(message.contains("may still be open"), "{message}");
    assert!(message.contains(&old), "{message}");
    assert_eq!(f.rows(), 2);
}

/// Round 2 item 2, re-pinned by #34: a close forwarded without its add is refused by its own
/// guard (the add it names in `by` is not there), so nothing lands and the lost answer
/// settles `NotRecorded` -- the close can no longer land alone to make the write
/// inconsistent.
#[test]
fn add_supersedes_close_without_add_writes_nothing_and_settles_not_recorded() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    let before = f.rows();
    // Post 2 forwards only the close statement, then loses the answer.
    f.arm(2, Action::ForwardSecondThenTimeout);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let err = f.add_args(a).unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.rows(), before, "the close did not land without its add");
}

/// #34 r2: the add statement fails while its close runs. The close's guard must refuse it --
/// the add it names in `by` never landed -- so nothing is written and the busy pipeline
/// settles `NotRecorded`; the old code let the close land and answered `inconsistent pair
/// write`, leaving the old reminder closed by a replacement that does not exist.
#[test]
fn add_supersedes_close_without_its_add_is_refused_by_the_guard() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    let before = f.rows();
    // Post 2 runs the close statement alone and answers the add's slot SQLITE_BUSY.
    f.arm(2, Action::ForwardSecondThenBusy);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let err = f.add_args(a).unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.rows(), before, "the close did not land without its add");
}

/// Round 2 item 7: an `INSERT OR IGNORE` that affects no row (id collision) in the
/// pair write refuses by naming the colliding event, like `write_event` -- it does
/// not settle to `Written` just because a row with that id exists.
#[test]
fn add_supersedes_id_collision_refuses_instead_of_reporting_written() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    // Post 2 lands a row with the add's id first, so the forwarded pair's add
    // insert affects no row.
    f.arm(2, Action::CollideFirst);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let err = f.add_args(a).unwrap_err();
    let text = message(err);
    assert!(text.contains("already exists"), "{text}");
}

/// Round 2 items 3+4+9: after an edit, `--match` searches the edited text,
/// `classify` (through `add`) dedups against it, and the lean edit line is rendered.
#[test]
fn edited_text_is_what_match_classify_and_lean_edit_report() {
    let f = Fixture::new();
    let on = on_in_days(5);
    let id = added_id(&f.add_on("Alpha task about marmots", &on));
    let out = f
        .edit(&id, "Charlie task about quokkas", None, false)
        .unwrap();
    // Lean edit output.
    assert_eq!(
        remind_store::render_lean("edit", &out),
        format!("edited {id} {} +08:00\n", &on[..10])
    );
    // --match finds the edited text and no longer the replaced one.
    for (term, hits) in [("quokkas", 1usize), ("marmots", 0)] {
        let out = remind_store::list_with(f.root(), ListFilter::Open, None, Some(term), &f.ledger)
            .unwrap();
        assert_eq!(
            out["reminders"].as_array().unwrap().len(),
            hits,
            "{term}: {out}"
        );
        if hits == 1 {
            assert_eq!(out["reminders"][0]["id"], id.as_str(), "{out}");
        }
    }
    // classify through add: the edited wording at the same instant is `exists`;
    // the replaced wording is a new reminder.
    let out = f.add_args(args("Charlie task about quokkas", &on)).unwrap();
    assert_eq!(out["outcome"], "exists", "{out}");
    assert_eq!(out["reminder"]["id"], id.as_str(), "{out}");
    let out = f.add_args(args("Alpha task about marmots", &on)).unwrap();
    assert_ne!(added_id(&out), id, "{out}");
}

/// Round 2 item 6: `previous_text` follows only the add and edit events, and stops
/// at the close -- a text on any other event, or an edit after the close, does not
/// feed it.
#[test]
fn previous_text_follows_only_add_and_edit_and_stops_at_the_close() {
    let f = Fixture::new();
    f.list(ListFilter::All);
    let due_at = cort::remind::parse_on("2099-01-01+00:00")
        .unwrap()
        .due_at
        .to_string();
    let a1 = "aa00000000000001";
    for event in [
        json!({"id": a1, "kind": "add", "text": "original wording", "lead": 1,
             "on": "2099-01-01", "utc_offset": "+00:00", "due_at": due_at, "recorded_at": "10"}),
        json!({"id": "bb00000000000002", "kind": "snooze", "reminder": a1,
             "text": "bogus unknown text", "recorded_at": "20"}),
        json!({"id": "cc00000000000003", "kind": "defer", "reminder": a1,
             "text": "bogus defer text", "on": "2099-01-01", "utc_offset": "+00:00",
             "due_at": due_at, "recorded_at": "25"}),
        json!({"id": "dd00000000000004", "kind": "edit", "reminder": a1,
             "text": "second wording", "recorded_at": "30"}),
        json!({"id": "ee00000000000005", "kind": "close", "reminder": a1,
             "reason": "done", "recorded_at": "40"}),
        json!({"id": "ff00000000000006", "kind": "edit", "reminder": a1,
             "text": "third wording", "recorded_at": "50"}),
    ] {
        f.insert_event(&event);
    }
    let one =
        remind_store::list_with(f.root(), ListFilter::Open, Some(a1), None, &f.ledger).unwrap();
    let r = &one["reminders"][0];
    assert_eq!(r["text"], "second wording", "{one}");
    let events = r["events"].as_array().unwrap();
    let first_edit = events
        .iter()
        .find(|e| e["id"] == "dd00000000000004")
        .unwrap();
    assert_eq!(
        first_edit["previous_text"], "original wording",
        "{events:?}"
    );
    let late_edit = events
        .iter()
        .find(|e| e["id"] == "ff00000000000006")
        .unwrap();
    assert!(
        late_edit.get("previous_text").is_none(),
        "an edit after the close carries no previous_text: {late_edit}"
    );
}

/// Round 2 item 9: `note rm` on one reminder retracts only that reminder's note;
/// the other reminder's notes are untouched.
#[test]
fn note_rm_on_one_reminder_leaves_the_others_notes_alone() {
    let f = Fixture::new();
    let a = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    let b = added_id(&f.add_on("Upgrade cort", &on_in_days(4)));
    f.defer(&a, &on_in_days(8), Some("a only note".into()), None)
        .unwrap();
    f.defer(&b, &on_in_days(8), Some("b first note".into()), None)
        .unwrap();
    f.defer(&b, &on_in_days(9), Some("b second note".into()), None)
        .unwrap();
    let out = f.note_rm(&b, 1, false).unwrap();
    assert_eq!(out["reminder"]["note"], "b second note", "{out}");
    let one_a =
        remind_store::list_with(f.root(), ListFilter::Open, Some(&a), None, &f.ledger).unwrap();
    let notes = one_a["reminders"][0]["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{one_a}");
    assert_eq!(notes[0]["retracted"], false, "{notes:?}");
    assert_eq!(one_a["reminders"][0]["note"], "a only note", "{one_a}");
}

/// Round 2 item 9: `add --supersedes` with the same text and date as the old
/// reminder is a re-file of it -- the `Exists` dedup must not swallow it.
#[test]
fn add_supersedes_with_same_text_and_date_is_not_swallowed_by_exists() {
    let f = Fixture::new();
    let on = on_in_days(5);
    let old = added_id(&f.add_on("Reboot the NUC", &on));
    let before = f.rows();
    let mut a = args("Reboot the NUC", &on);
    a.supersedes = Some(old.clone());
    let out = f.add_args(a).unwrap();
    let new = added_id(&out);
    assert_ne!(new, old, "{out}");
    assert_eq!(f.rows(), before + 2);
    let closed = f.list(ListFilter::Closed);
    assert_eq!(closed["reminders"][0]["id"], old.as_str(), "{closed}");
    assert_eq!(
        closed["reminders"][0]["label"],
        format!("superseded by {}", &new[..8])
    );
}

/// Round 2 item 9: the lean line of a dry-run defer, close, edit and note rm.
#[test]
fn lean_dry_run_lines_for_defer_close_edit_and_note_rm() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.defer(&id, &on_in_days(8), Some("a note".into()), None)
        .unwrap();
    let out = f.defer_dry(&id, &on_in_days(9), None).unwrap();
    assert_eq!(
        remind_store::render_lean("defer", &out),
        format!("dry-run: defer {id}\n")
    );
    let out = f
        .close_dry(&id, CloseReason::Done, None, None, None)
        .unwrap();
    assert_eq!(
        remind_store::render_lean("close", &out),
        format!("dry-run: close {id} done\n")
    );
    let out = f.edit(&id, "Reboot the NUC later", None, true).unwrap();
    assert_eq!(
        remind_store::render_lean("edit", &out),
        format!("dry-run: edit {id}\n")
    );
    let out = f.note_rm(&id, 1, true).unwrap();
    assert_eq!(
        remind_store::render_lean("note-rm", &out),
        format!("dry-run: note_retract {id} 1\n")
    );
}

/// Round 2 item 3: no dry run ever writes -- including the local snapshot. The
/// snapshot file's bytes and its event ids are unchanged after every dry-run verb,
/// refused ones included (the refusals are the paths that settle a snapshot).
#[test]
fn dry_runs_leave_the_local_snapshot_untouched() {
    let f = Fixture::with_origin("snap-dry-run-round2");
    let on = on_in_days(4);
    let a = added_id(&f.add_on("Reboot the NUC", &on));
    let c = added_id(&f.add_on("Rotate the Turso token", &on_in_days(6)));
    f.defer(&a, &on_in_days(8), Some("a note".into()), None)
        .unwrap();
    f.close(&c, CloseReason::Done, None, None, None, None)
        .unwrap();
    let unchanged = |f: &Fixture, what: &str| {
        let before_ids = snapshot_ids(f);
        let before = std::fs::read(snapshot_file(f)).unwrap();
        (before_ids, before, what.to_string())
    };
    let assert_unchanged = |f: &Fixture, before: &(Vec<String>, Vec<u8>, String)| {
        assert_eq!(
            std::fs::read(snapshot_file(f)).unwrap(),
            before.1,
            "snapshot file changed after {}",
            before.2
        );
        assert_eq!(
            snapshot_ids(f),
            before.0,
            "snapshot ids changed after {}",
            before.2
        );
    };
    // add: a new task, an exact exists, a supersedes of an unknown id, a valid
    // supersedes pair.
    let before = unchanged(&f, "dry-run add");
    let mut new = args("Upgrade cort", &on_in_days(9));
    new.dry_run = true;
    f.add_args(new).unwrap();
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run add exists");
    let mut dup = args("Reboot the NUC", &on_in_days(8));
    dup.dry_run = true;
    let out = f.add_args(dup).unwrap();
    assert_eq!(out["outcome"], "exists", "{out}");
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run add --supersedes unknown");
    let mut bad = args("Upgrade cort", &on_in_days(9));
    bad.supersedes = Some("ffffffffffffffff".into());
    bad.dry_run = true;
    assert!(f.add_args(bad).is_err());
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run add --supersedes");
    let mut sup = args("Reboot the NUC again", &on_in_days(10));
    sup.supersedes = Some(a.clone());
    sup.dry_run = true;
    f.add_args(sup).unwrap();
    assert_unchanged(&f, &before);
    // defer: valid, unknown id, closed reminder.
    let before = unchanged(&f, "dry-run defer");
    f.defer_dry(&a, &on_in_days(11), None).unwrap();
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run defer unknown");
    assert!(f
        .defer_dry("ffffffffffffffff", &on_in_days(11), None)
        .is_err());
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run defer closed");
    assert!(f.defer_dry(&c, &on_in_days(11), None).is_err());
    assert_unchanged(&f, &before);
    // close: valid, unknown id, already closed.
    let before = unchanged(&f, "dry-run close");
    f.close_dry(&a, CloseReason::Done, None, None, None)
        .unwrap();
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run close unknown");
    assert!(f
        .close_dry("ffffffffffffffff", CloseReason::Done, None, None, None)
        .is_err());
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run close closed");
    assert!(f
        .close_dry(&c, CloseReason::Done, None, None, None)
        .is_err());
    assert_unchanged(&f, &before);
    // edit: valid, closed reminder.
    let before = unchanged(&f, "dry-run edit");
    f.edit(&a, "Reboot the NUC soon", None, true).unwrap();
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run edit closed");
    assert!(f.edit(&c, "anything", None, true).is_err());
    assert_unchanged(&f, &before);
    // note rm: valid, missing note, unknown reminder.
    let before = unchanged(&f, "dry-run note rm");
    f.note_rm(&a, 1, true).unwrap();
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run note rm missing");
    assert!(f.note_rm(&a, 99, true).is_err());
    assert_unchanged(&f, &before);
    let before = unchanged(&f, "dry-run note rm unknown");
    assert!(f.note_rm("ffffffffffffffff", 1, true).is_err());
    assert_unchanged(&f, &before);
}

#[test]
fn a_reminder_whose_request_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    f.list(ListFilter::All);
    let before = f.posts();
    // Post 1 reads, post 2 is the insert; a read-back would be post 3.
    f.arm(2, Action::NeverSent);
    let err = f
        .add_args(args("NUC boot auto-recovery", &on_in_days(3)))
        .unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.posts(), before + 2);
    assert_eq!(f.rows(), 0);
}

#[test]
fn a_reminder_that_may_have_been_sent_still_reads_back() {
    let f = Fixture::new();
    f.list(ListFilter::All);
    let before = f.posts();
    f.arm(2, Action::TimeoutOnly);
    let err = f
        .add_args(args("NUC boot auto-recovery", &on_in_days(3)))
        .unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.posts(), before + 3);
}

#[test]
fn a_pair_write_whose_request_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    let before = f.posts();
    // Post 1 reads, post 2 is the paired write; the settle would read ids back as posts 3, 4.
    f.arm(2, Action::NeverSent);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old);
    let err = f.add_args(a).unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.posts(), before + 2);
    assert_eq!(f.rows(), 1);
}

/// The review's low item, re-pinned by #34: the close can no longer pre-land without its add
/// (its guard refuses -- the add it names in `by` is not there), so the reduced post writes
/// nothing and the full pair that follows lands both events instead of colliding.
#[test]
fn add_supersedes_close_cannot_pre_land_without_its_add() {
    let f = Fixture::new();
    let old = added_id(&f.add_on("Reboot the NUC", &on_in_days(3)));
    f.list(ListFilter::All);
    f.arm(2, Action::CollideSecond);
    let mut a = args("Reboot the NUC after the move", &on_in_days(4));
    a.supersedes = Some(old.clone());
    let out = f.add_args(a).unwrap();
    assert_eq!(out["outcome"], "added", "{out}");
    assert!(
        out.get("superseded_close_failed").is_none(),
        "the pair completed: {out}"
    );
    // The old reminder's add, and the pair's add and close: nothing pre-landed.
    assert_eq!(f.rows(), 3, "{out}");
}

/// #29 helpers: seed a memory entry straight through the fixture transport, as
/// `insert_event` seeds reminders.
impl Fixture {
    fn memory_entry(
        &self,
        id: &str,
        key: &str,
        claim: &str,
        waiting_until: Option<&str>,
    ) -> cort::memory::MemoryEntry {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        cort::memory::MemoryEntry {
            id: id.into(),
            key: key.into(),
            claim: claim.into(),
            source: format!(".cort-unsourced/{id}"),
            source_line: 1,
            source_sha256: String::new(),
            unsourced: true,
            source_line_sha256: None,
            recorded_at: now.to_string(),
            supersedes: None,
            resolves: Vec::new(),
            recorded_machine: None,
            recorded_machine_source: None,
            origin_project: None,
            origin_entry: None,
            waiting_until: waiting_until.map(str::to_string),
            corrected: None,
        }
    }
    fn insert_memory(&self, entry: &cort::memory::MemoryEntry) {
        let project = memory_store::project(self.root()).unwrap();
        // Ensure the memory table exists before the raw insert.
        let _ = self.ledger.read(&project).unwrap();
        let body = serde_json::to_value(entry)
            .unwrap()
            .to_string()
            .replace('\'', "''");
        self.query(&format!(
            "INSERT INTO project_memory VALUES ('{project}', '{}', '{body}')",
            entry.id
        ))
        .unwrap();
    }
    fn memory_rows(&self) -> usize {
        self.query("SELECT id FROM project_memory")
            .map(|r| r.len())
            .unwrap_or(0)
    }
    fn active_memory(&self, key: &str) -> Vec<cort::memory::MemoryEntry> {
        let project = memory_store::project(self.root()).unwrap();
        let ledger = self.ledger.read(&project).unwrap();
        let replaced: std::collections::HashSet<&str> = ledger
            .entries
            .iter()
            .flat_map(|e| {
                e.supersedes
                    .iter()
                    .chain(e.resolves.iter())
                    .map(String::as_str)
            })
            .collect();
        let mut active: Vec<_> = ledger
            .entries
            .iter()
            .filter(|e| e.key == key && !replaced.contains(e.id.as_str()))
            .cloned()
            .collect();
        active.sort_by(|a, b| a.id.cmp(&b.id));
        active
    }
}

#[test]
fn done_without_note_is_refused_and_other_reasons_need_none() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Ask the DBA about the AP101 index", &on_in_days(3)));
    let before = f.rows();
    let posts = f.posts();
    let err = message(
        f.close_memory(&id, CloseReason::Done, None, None, false)
            .unwrap_err(),
    );
    assert!(err.starts_with("remind_note_required"), "{err}");
    assert_eq!(f.rows(), before);
    assert_eq!(f.posts(), posts, "refused before any read");
    // moot and duplicate/superseded shapes stay note-free (moot shown here).
    let out = f
        .close_memory(&id, CloseReason::Moot, None, None, false)
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
}

#[test]
fn memory_key_with_a_non_done_reason_is_refused_before_any_write() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Ask the DBA about the AP101 index", &on_in_days(3)));
    let before = f.rows();
    let err = message(
        f.close_memory(
            &id,
            CloseReason::Moot,
            Some("never mind".into()),
            Some("ap101-index".into()),
            false,
        )
        .unwrap_err(),
    );
    assert!(err.starts_with("remind_memory_unexpected"), "{err}");
    assert_eq!(f.rows(), before);
    assert_eq!(f.memory_rows(), 0);
}

#[test]
fn done_with_memory_replay_supersedes_the_waiting_entry() {
    // The 2026-12-15 replay (#29): a waiting memory, then the done close carrying
    // its result supersedes it, so recall of the topic ranks the result first and
    // the old waiting entry is gone.
    let f = Fixture::new();
    f.insert_memory(&f.memory_entry(
        "1111111111111111",
        "ap101-index",
        "wait DBA build formal index AP101",
        Some("2000-01-01"),
    ));
    let id = added_id(&f.add_on("Ask DBA about AP101 index", &on_in_days(3)));
    let out = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            Some("ap101-index".into()),
            false,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["memory_recorded"], json!(true), "{out}");
    assert_eq!(out["superseded_memory"], "1111111111111111", "{out}");
    assert_eq!(out["memory"]["supersedes"], "1111111111111111", "{out}");
    assert_eq!(
        out["memory"]["claim"], "DBA built the formal AP101 index",
        "{out}"
    );
    assert!(out["memory"].get("waiting_until").is_none(), "{out}");
    let active = f.active_memory("ap101-index");
    assert_eq!(active.len(), 1, "{active:?}");
    assert_ne!(active[0].id, "1111111111111111");
    // Recall-equivalent selection over the active set: the result is the hit, the
    // waiting entry absent (superseded entries never surface).
    let (ids, _) = cort::memory::recall_selection("AP101 index", &active);
    assert_eq!(ids, vec![active[0].id.clone()]);
}

#[test]
fn done_with_memory_and_conflicting_keys_lands_close_but_not_memory() {
    let f = Fixture::new();
    f.insert_memory(&f.memory_entry("1111111111111111", "ap101-index", "wait DBA index A", None));
    f.insert_memory(&f.memory_entry("2222222222222222", "ap101-index", "wait DBA index B", None));
    let id = added_id(&f.add_on("Ask DBA about AP101 index", &on_in_days(3)));
    let out = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            Some("ap101-index".into()),
            false,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["memory_record_failed"], json!(true), "{out}");
    let ids = out["memory_active_ids"].as_array().unwrap();
    assert_eq!(ids.len(), 2, "{out}");
    let cmd = out["memory_command"].as_str().unwrap();
    assert!(cmd.contains("cort memory resolve"), "{cmd}");
    assert!(
        cmd.contains("1111111111111111") && cmd.contains("2222222222222222"),
        "{cmd}"
    );
    // Nothing half-written to memory: both originals still active, no result entry.
    assert_eq!(f.active_memory("ap101-index").len(), 2);
    assert_eq!(f.memory_rows(), 2);
}

#[test]
fn done_with_memory_and_no_active_entry_is_a_named_partial_commit() {
    let f = Fixture::new();
    let id = added_id(&f.add_on("Ask DBA about AP101 index", &on_in_days(3)));
    let out = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            Some("no-such-key".into()),
            false,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    assert_eq!(out["memory_record_failed"], json!(true), "{out}");
    let cmd = out["memory_command"].as_str().unwrap();
    assert!(
        cmd.starts_with("cort memory record --key 'no-such-key'"),
        "{cmd}"
    );
    assert!(!cmd.contains("--supersedes"), "{cmd}");
    assert_eq!(f.memory_rows(), 0);
}

#[test]
fn done_without_memory_returns_candidates_and_writes_no_memory() {
    let f = Fixture::new();
    f.insert_memory(&f.memory_entry(
        "1111111111111111",
        "ap101-index",
        "wait DBA build formal index AP101",
        Some("2000-01-01"),
    ));
    let id = added_id(&f.add_on("Ask DBA about AP101 index", &on_in_days(3)));
    let out = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            None,
            false,
        )
        .unwrap();
    assert_eq!(out["outcome"], "closed", "{out}");
    let candidates = out["memory_candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{out}");
    assert_eq!(candidates[0]["id"], "1111111111111111", "{out}");
    assert_eq!(candidates[0]["key"], "ap101-index", "{out}");
    assert!(out["next"].as_str().unwrap().contains("--memory"), "{out}");
    // Memory untouched: the waiting entry is still the sole active one.
    let active = f.active_memory("ap101-index");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "1111111111111111");
}

#[test]
fn dry_run_done_close_writes_no_reminder_and_no_memory() {
    let f = Fixture::new();
    f.insert_memory(&f.memory_entry(
        "1111111111111111",
        "ap101-index",
        "wait DBA build formal index AP101",
        Some("2000-01-01"),
    ));
    let id = added_id(&f.add_on("Ask DBA about AP101 index", &on_in_days(3)));
    let reminder_rows = f.rows();
    let memory_rows = f.memory_rows();
    let out = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            Some("ap101-index".into()),
            true,
        )
        .unwrap();
    assert_eq!(out["dry_run"], json!(true), "{out}");
    assert_eq!(out["would_record_memory"], json!(true), "{out}");
    assert_eq!(
        out["memory_active_ids"],
        json!(["1111111111111111"]),
        "{out}"
    );
    let out2 = f
        .close_memory(
            &id,
            CloseReason::Done,
            Some("DBA built the formal AP101 index".into()),
            None,
            true,
        )
        .unwrap();
    assert_eq!(
        out2["memory_candidates"].as_array().unwrap().len(),
        1,
        "{out2}"
    );
    assert_eq!(f.rows(), reminder_rows);
    assert_eq!(f.memory_rows(), memory_rows);
}

/// `add --wake`, `wake --to` and `wake --none`: the list JSON carries `wake` only while one is
/// set, a repeat writes nothing, and a closed reminder refuses.
#[test]
fn wake_is_set_changed_cleared_and_kept_across_a_defer() {
    let f = Fixture::new();
    let wake = |id: &str, to: Option<&str>, dry: bool| {
        remind_store::wake_with(f.root(), id, to, None, dry, &f.ledger)
    };
    let listed = || f.list(ListFilter::Open)["reminders"][0].clone();
    let add = |text: &str, to: Option<&str>| {
        let mut a = args(text, &on_in_days(3));
        a.wake = to.map(str::to_string);
        remind_store::add_with(f.root(), a, &f.ledger)
    };
    let id = added_id(&add("check the poll", None).unwrap());
    assert!(listed().get("wake").is_none());
    let before = f.rows();
    let dry = wake(&id, Some("NUC11i5/persona"), true).unwrap();
    assert_eq!(dry["would_write"]["wake"], "NUC11i5/persona", "{dry}");
    assert_eq!(
        remind_store::render_lean("wake", &dry),
        format!("dry-run: wake {id}\n")
    );
    assert_eq!(f.rows(), before);
    let out = wake(&id, Some("NUC11i5/persona"), false).unwrap();
    assert_eq!(out["outcome"], "wake_set", "{out}");
    assert_eq!(
        remind_store::render_lean("wake", &out),
        format!("wake_set {id} NUC11i5/persona\n")
    );
    let due = listed()["due_at"].clone();
    // The same window again: nothing is written.
    for dry in [false, true] {
        let same = wake(&id, Some("NUC11i5/persona"), dry).unwrap();
        assert_eq!(same["outcome"], "unchanged", "{same}");
    }
    assert_eq!(f.rows(), before + 1);
    f.defer(&id, &on_in_days(5), None, None).unwrap();
    assert_eq!(listed()["wake"], "NUC11i5/persona");
    assert_ne!(listed()["due_at"], due);
    // An `exists` add writes nothing, so it says how to set the window that was asked for.
    let mut again = args("check the poll", &on_in_days(5));
    again.wake = Some("gpu/cortgpu".into());
    let exists = remind_store::add_with(f.root(), again, &f.ledger).unwrap();
    assert_eq!(exists["outcome"], "exists", "{exists}");
    let command = format!("cort remind wake {id} --to gpu/cortgpu");
    assert_eq!(exists["wake_command"], command.as_str());
    let lean = remind_store::render_lean("add", &exists);
    assert!(
        lean.ends_with(&format!(" wake_command=\"{command}\"\n")),
        "{lean}"
    );
    let cleared = wake(&id, None, false).unwrap();
    assert_eq!(cleared["outcome"], "wake_cleared", "{cleared}");
    assert_eq!(
        remind_store::render_lean("wake", &cleared),
        format!("wake_cleared {id} -\n")
    );
    assert!(listed().get("wake").is_none());
    f.close(&id, CloseReason::Moot, None, None, None, None)
        .unwrap();
    let err = message(wake(&id, Some("a/b"), false).unwrap_err());
    assert!(err.starts_with("remind_closed"), "{err}");
    let out = add("another task entirely", Some("gpu/cortgpu")).unwrap();
    assert_eq!(out["reminder"]["wake"], "gpu/cortgpu", "{out}");
    let err = message(add("third thing", Some("no slash")).unwrap_err());
    assert!(err.starts_with("remind_wake_invalid"), "{err}");
}
