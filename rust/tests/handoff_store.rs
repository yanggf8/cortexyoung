//! Store tests for `cort::handoff_store`: snap → list, sleep → list, adopt/drop by prefix,
//! against the in-memory Hrana double the remind store tests use. The verbs are the ones the
//! CLI dispatches to; nothing here reads a config or the network.

use cort::handoff::HandoffItem;
use cort::handoff_store::{self, SleepArgs, SnapArgs};
use cort::memory_store::{Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum Action {
    /// Forward the post (so it commits), then lose both answers.
    ForwardThenTimeout,
    /// Lose the answer without forwarding: the write never lands.
    TimeoutOnly,
    /// Run this SQL on the database first (another session's write landing in the gap between
    /// this command's read and its write), then forward the post untouched.
    InjectThenForward(String),
    /// A connect failure: the request never left.
    NeverSent,
}

#[derive(Default)]
struct Control {
    posts: usize,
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
            Some(Action::InjectThenForward(sql)) => {
                let injected = json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                    .to_string();
                self.inner.post(url, injected.as_bytes(), &[])?;
                self.inner.post(url, body, headers)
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

/// The handoff verbs never write a local snapshot, but they share the memory data directory
/// with the ones that do; every test points it at one temp directory set once, as the remind
/// store tests do.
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
        Self::with_origin("handoffs")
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

    fn rows(&self) -> usize {
        self.query("SELECT id FROM project_handoffs").len()
    }

    fn snap(&self, session: &str, texts: &[&str]) -> Value {
        handoff_store::snap_with(
            self.root(),
            SnapArgs {
                session: session.into(),
                items: texts.iter().map(|text| item(text)).collect(),
                harness: None,
            },
            &self.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap()
    }

    fn snap_items(&self, session: &str, items: Vec<HandoffItem>) -> Value {
        handoff_store::snap_with(
            self.root(),
            SnapArgs {
                session: session.into(),
                items,
                harness: None,
            },
            &self.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap()
    }

    fn sleep(&self, session: &str, statuses: &[(&str, &str)]) -> Value {
        handoff_store::sleep_with(
            self.root(),
            SleepArgs {
                session: session.into(),
                items: statuses
                    .iter()
                    .map(|(text, status)| {
                        let mut i = item(text);
                        i.status = Some(status.to_string());
                        i
                    })
                    .collect(),
                harness: None,
            },
            &self.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap()
    }

    fn list(&self, role: Option<&str>, all: bool) -> Value {
        handoff_store::list_with(self.root(), role, all, &self.ledger).unwrap()
    }
}

fn item(text: &str) -> HandoffItem {
    HandoffItem {
        text: text.into(),
        probe: None,
        until: None,
        status: None,
        why: None,
        origin: None,
    }
}

fn message(err: LedgerError) -> String {
    match err {
        LedgerError::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

fn ids_of(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn snap_then_list_and_a_later_snap_replaces() {
    let f = Fixture::new();
    let first = f.snap("s1", &["finish the gate", "re-read §5"]);
    assert_eq!(first["outcome"], "snapped");
    assert_eq!(first["items_written"], 2);
    let event = first["event"].as_str().unwrap();
    assert_eq!(event.len(), 16);
    // The reply reports the effective snap: its own items here.
    assert_eq!(first["effective"]["event"].as_str().unwrap(), event);
    assert_eq!(first["effective"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(f.rows(), 1);
    let list = f.list(None, false);
    assert_eq!(ids_of(&list), [format!("{event}:0"), format!("{event}:1")]);
    // A zero-item snap carries the items forward, and list keeps addressing them by the first
    // snap's ids.
    let second = f.snap("s1", &[]);
    let second_event = second["event"].as_str().unwrap();
    assert_ne!(event, second_event);
    assert_eq!(second["effective"]["carried_from"].as_str().unwrap(), event);
    assert_eq!(
        ids_of(&f.list(None, false)),
        [format!("{event}:0"), format!("{event}:1")]
    );
    // A snap with new items replaces them.
    f.snap("s1", &["write the report"]);
    let list = f.list(None, false);
    assert_eq!(ids_of(&list).len(), 1);
    assert_eq!(list["items"][0]["text"], "write the report");
}

#[test]
fn sleep_then_list_shows_statuses_and_open_items() {
    let f = Fixture::new();
    f.snap("s1", &["finish the gate", "watch the fleet"]);
    let slept = f.sleep(
        "s1",
        &[
            ("finish the gate", "done"),
            ("watch the fleet", "handed_over"),
        ],
    );
    assert_eq!(slept["outcome"], "slept");
    assert_eq!(slept["items_written"], 2);
    let items = slept["items"].as_array().unwrap();
    assert_eq!(items[0]["state"], "done");
    assert_eq!(items[1]["state"], "open");
    assert_eq!(items[1]["status"], "handed_over");
    // The list shows the open item by default and the closed one with --all.
    let open = f.list(None, false);
    assert_eq!(ids_of(&open).len(), 1);
    assert_eq!(open["items"][0]["status"], "handed_over");
    let all = f.list(None, true);
    assert_eq!(ids_of(&all).len(), 2);
    // --role filters: new rows carry `(none)`, an older row the role it was written with.
    f.snap("s2", &["review the PR"]);
    assert_eq!(ids_of(&f.list(Some("integrator"), false)).len(), 0);
    f.query("UPDATE project_handoffs SET body = json_set(body, '$.role', 'integrator') WHERE json_extract(body, '$.session') = 's1'");
    assert_eq!(ids_of(&f.list(Some("(none)"), false)).len(), 1);
    assert_eq!(ids_of(&f.list(Some("integrator"), false)).len(), 1);
    // The session list says who slept.
    let sessions = f.list(Some("integrator"), true)["sessions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session"], "s1");
    assert_eq!(sessions[0]["slept"], true);
}

#[test]
fn adopt_and_drop_by_prefix_close_items() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish the gate", "re-read §5"]);
    let event = snap["event"].as_str().unwrap();
    // A unique 8-character prefix of the event id plus the index.
    let prefix = &event[..8];
    let adopted =
        handoff_store::adopt_with(f.root(), &format!("{prefix}:1"), "  s2  ", None, &f.ledger)
            .unwrap();
    assert_eq!(adopted["outcome"], "adopted");
    assert_eq!(adopted["item"]["id"], format!("{event}:1"));
    assert_eq!(adopted["item"]["state"], "adopted");
    assert_eq!(adopted["item"]["adopted_by"], "s2");
    // The full id works too; a drop with a why records it.
    let dropped = handoff_store::drop_with(
        f.root(),
        &format!("{event}:0"),
        Some("moot after the audit".into()),
        Some("  s-drop  ".into()),
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(dropped["outcome"], "dropped");
    assert_eq!(dropped["item"]["dropped_by"], "s-drop");
    assert_eq!(dropped["item"]["why"], "moot after the audit");
    // Nothing open remains; adopting again is refused on a closed item.
    assert_eq!(ids_of(&f.list(None, false)).len(), 0);
    let again = handoff_store::adopt_with(f.root(), &format!("{prefix}:0"), "s3", None, &f.ledger)
        .unwrap_err();
    assert!(
        message(again).starts_with("handoff_item_closed: "),
        "expected handoff_item_closed"
    );
    // Unknown ids refuse with the handoff vocabulary.
    for raw in ["bbbbbbbb:0", "short:0", "nocolon"] {
        let err = handoff_store::adopt_with(f.root(), raw, "s3", None, &f.ledger).unwrap_err();
        assert!(message(err).starts_with("handoff_"), "{raw}");
    }
}

#[test]
fn a_lost_write_response_is_settled_by_reading_the_id_back() {
    let f = Fixture::new();
    f.snap("s1", &["finish the gate"]);
    assert_eq!(f.rows(), 1);
    let snap_args = |session: &str, text: &str| SnapArgs {
        session: session.into(),
        items: vec![item(text)],
        harness: None,
    };
    // Posts 1-2 were the first snap's read and insert; post 4 is this snap's insert. Forward
    // it, lose both answers: the read-back of the id settles it as written.
    f.arm(2, Action::ForwardThenTimeout);
    let out = handoff_store::snap_with(
        f.root(),
        snap_args("s2", "write the report"),
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(out["outcome"], "snapped");
    assert_eq!(f.rows(), 2);
    // The same post lost without forwarding wrote nothing.
    f.arm(2, Action::TimeoutOnly);
    let err = handoff_store::snap_with(
        f.root(),
        snap_args("s3", "nothing"),
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    match err {
        LedgerError::NotRecorded { .. } => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.rows(), 2);
}

#[test]
fn writes_validate_before_the_network() {
    let f = Fixture::new();
    let posts = f.control.lock().unwrap().posts;
    let err = handoff_store::snap_with(
        f.root(),
        SnapArgs {
            session: "s1".into(),
            items: vec![item(&"x".repeat(301))],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    assert!(message(err).starts_with("handoff_item_too_long"));
    // A sleep item without a status word is refused before any network post.
    let err = handoff_store::sleep_with(
        f.root(),
        SleepArgs {
            session: "s1".into(),
            items: vec![item("work")],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    assert!(message(err).starts_with("handoff_status_required"));
    assert_eq!(f.control.lock().unwrap().posts, posts);
    // An empty sleep is allowed: the session ended with nothing to hand over.
    let slept = f.sleep("s9", &[]);
    assert_eq!(slept["items_written"], 0);
}

#[test]
fn reads_cover_the_alias_component_and_provision_the_table() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish the gate"]);
    let event = snap["event"].as_str().unwrap();
    // Move the row to another project id: the current project reads nothing until the two are
    // aliased. The alias empty check counts handoff events, so the old id needs nothing else.
    let old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    f.query(&format!("UPDATE project_handoffs SET project = '{old}'"));
    assert_eq!(ids_of(&f.list(None, false)).len(), 0);
    cort::memory_store::alias_add_with(
        f.root(),
        cort::memory_store::AliasFrom::Project(old.into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(ids_of(&f.list(None, false)), [format!("{event}:0")]);
    // A fresh database answers empty and leaves the table behind.
    let fresh = Fixture::with_origin("handoffs-fresh");
    assert_eq!(ids_of(&fresh.list(None, false)).len(), 0);
    let tables = fresh.query("SELECT name FROM sqlite_master WHERE name='project_handoffs'");
    assert_eq!(tables.len(), 1);
}

#[test]
fn lean_renders_no_empty_field_and_never_the_probe() {
    let f = Fixture::new();
    let mut probed = item("watch the fleet");
    probed.probe = Some("cort status --root .".into());
    probed.until = Some("2099-12-20".into());
    let snap = f.snap_items("s1", vec![probed, item("plain")]);
    let event = snap["event"].as_str().unwrap();
    let lean = handoff_store::render_lean("snap", &snap);
    assert_eq!(lean, format!("snapped {event} items=2\n"));
    let slept = f.sleep(
        "s1",
        &[("watch the fleet", "handed_over"), ("plain", "done")],
    );
    let lean = handoff_store::render_lean("sleep", &slept);
    assert_eq!(
        lean,
        format!(
            "slept {} items=2 open=1\n",
            slept["event"].as_str().unwrap()
        )
    );
    let sleep_event = slept["event"].as_str().unwrap();
    let list = f.list(None, false);
    let lean = handoff_store::render_lean("list", &list);
    let line = lean.lines().next().unwrap();
    let fields: Vec<&str> = line.split('\t').collect();
    assert_eq!(fields.len(), 5);
    assert!(fields.iter().all(|f| !f.is_empty()), "{line}");
    // After the sleep the open item belongs to the sleep's event, under the sleep's ids.
    assert_eq!(fields[0], format!("{}:0", &sleep_event[..8]));
    // An open sleep item shows its status word; the probe never appears.
    assert_eq!(fields[1], "handed_over");
    assert!(!lean.contains("cort status"));
    assert!(!lean.contains("2099-12-20"));
    let adopted = handoff_store::adopt_with(
        f.root(),
        &format!("{}:0", &sleep_event[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(
        handoff_store::render_lean("adopt", &adopted),
        format!("adopted {}:0\n", &sleep_event[..8])
    );
}

fn project_of(f: &Fixture) -> String {
    f.list(None, true)["project_id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn sleep_args(items: Vec<HandoffItem>) -> SleepArgs {
    SleepArgs {
        session: "s1".into(),
        items,
        harness: None,
    }
}

fn with_status(text: &str, status: &str) -> HandoffItem {
    let mut i = item(text);
    i.status = Some(status.to_string());
    i
}

/// snap1[A,B] -> sleep2(A done, B handed_over) -> snap3 on the same session id (what `--resume`
/// does), end to end through the store: the zero-item snap carries nothing, B stays open under
/// the sleep's id, A stays closed, and a snap with items adds its own beside B.
#[test]
fn a_resumed_session_keeps_its_handover_open_through_later_snaps() {
    let f = Fixture::new();
    f.snap("s1", &["A", "B"]);
    let slept = f.sleep("s1", &[("A", "done"), ("B", "handed_over")]);
    let sleep_event = slept["event"].as_str().unwrap().to_string();
    let resumed = f.snap("s1", &[]);
    assert_eq!(resumed["effective"]["items"].as_array().unwrap().len(), 0);
    assert!(resumed["effective"]["carried_from"].is_null());
    assert_eq!(
        ids_of(&f.list(None, false)),
        [format!("{sleep_event}:1")],
        "B stays open, A stays closed"
    );
    assert_eq!(ids_of(&f.list(None, true)).len(), 2);
    // A snap with items: B and the new item are both open.
    let third = f.snap("s1", &["C"]);
    let third_event = third["event"].as_str().unwrap();
    assert_eq!(
        ids_of(&f.list(None, false)),
        [format!("{sleep_event}:1"), format!("{third_event}:0")]
    );
    // An adopt of the handover stays adopted across later snaps.
    handoff_store::adopt_with(
        f.root(),
        &format!("{}:1", &sleep_event[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap();
    f.snap("s1", &[]);
    assert_eq!(ids_of(&f.list(None, false)), [format!("{third_event}:0")]);
}

#[test]
fn sleep_keeps_probe_and_until_per_item() {
    let f = Fixture::new();
    let mut kept = with_status("watch the fleet", "handed_over");
    kept.probe = Some("cort status --root .".into());
    kept.until = Some("2099-12-20".into());
    handoff_store::sleep_with(
        f.root(),
        sleep_args(vec![kept]),
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let list = f.list(None, false);
    assert_eq!(list["items"][0]["probe"], "cort status --root .");
    assert_eq!(list["items"][0]["until"], "2099-12-20");
}

#[test]
fn until_and_identity_are_refused_before_the_network() {
    let f = Fixture::new();
    let posts = f.control.lock().unwrap().posts;
    let with_until = |until: &str| {
        let mut i = item("t");
        i.until = Some(until.into());
        i
    };
    for (until, code) in [
        ("2026/12/20", "handoff_until_invalid"),
        ("2099-12-20 ", "handoff_until_invalid"),
        ("2020-01-01", "handoff_until_past"),
    ] {
        let err = handoff_store::snap_with(
            f.root(),
            SnapArgs {
                session: "s1".into(),
                items: vec![with_until(until)],
                harness: None,
            },
            &f.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap_err();
        assert!(message(err).starts_with(code), "{until}");
        let mut sleeping = with_until(until);
        sleeping.status = Some("handed_over".into());
        let err = handoff_store::sleep_with(
            f.root(),
            sleep_args(vec![sleeping]),
            &f.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap_err();
        assert!(message(err).starts_with(code), "sleep {until}");
    }
    let err = handoff_store::snap_with(
        f.root(),
        SnapArgs {
            session: "a\nb".into(),
            items: vec![],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    assert!(message(err).starts_with("handoff_control_chars"));
    let err =
        handoff_store::adopt_with(f.root(), "00112233:0", "x\ty", None, &f.ledger).unwrap_err();
    assert!(message(err).starts_with("handoff_control_chars"));
    assert_eq!(f.control.lock().unwrap().posts, posts, "no post was made");
    // Trimmed on the way in.
    let snapped = f.snap("  s1 ", &["x"]);
    assert_eq!(snapped["session"], "s1");
    assert_eq!(f.list(None, true)["sessions"][0]["session"], "s1");
}

#[test]
fn a_closed_item_refusal_names_who_closed_it() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["one", "two", "three"]);
    let event = snap["event"].as_str().unwrap();
    let prefix = &event[..8];
    handoff_store::adopt_with(f.root(), &format!("{prefix}:0"), "s2", None, &f.ledger).unwrap();
    handoff_store::drop_with(
        f.root(),
        &format!("{prefix}:1"),
        None,
        Some("s9".into()),
        None,
        &f.ledger,
    )
    .unwrap();
    let err = handoff_store::adopt_with(f.root(), &format!("{prefix}:0"), "s3", None, &f.ledger)
        .unwrap_err();
    assert_eq!(
        message(err),
        format!("handoff_item_closed: {event}:0 is adopted by s2")
    );
    let err = handoff_store::adopt_with(f.root(), &format!("{prefix}:1"), "s3", None, &f.ledger)
        .unwrap_err();
    assert_eq!(
        message(err),
        format!("handoff_item_closed: {event}:1 is dropped by s9")
    );
    let err = handoff_store::drop_with(
        f.root(),
        &format!("{prefix}:0"),
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap_err();
    assert_eq!(
        message(err),
        format!("handoff_item_closed: {event}:0 is adopted by s2")
    );
    // A drop that named no session says only that it was dropped.
    handoff_store::drop_with(
        f.root(),
        &format!("{prefix}:2"),
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    let err = handoff_store::adopt_with(f.root(), &format!("{prefix}:2"), "s3", None, &f.ledger)
        .unwrap_err();
    assert_eq!(
        message(err),
        format!("handoff_item_closed: {event}:2 is dropped")
    );
}

/// Another session's adopt lands between this adopt's read and its write. The first adopt in
/// event order wins; this one re-reads, sees it lost and says so, naming the winner. Its event
/// stays, and the fold reports it as a conflict on the item.
#[test]
fn an_adopt_that_lost_the_race_says_so_naming_the_winner() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish the gate"]);
    let event = snap["event"].as_str().unwrap();
    let project = project_of(&f);
    let rival = json!({
        "id": "cccc000000000001", "kind": "adopt", "session": "s-winner",
        "item": format!("{event}:0"), "recorded_at": "1",
    })
    .to_string();
    f.arm(
        2,
        Action::InjectThenForward(format!(
            "INSERT INTO project_handoffs VALUES ('{project}', 'cccc000000000001', '{rival}')"
        )),
    );
    let err = handoff_store::adopt_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap_err();
    let text = message(err);
    assert!(text.starts_with("handoff_adopt_lost: "), "{text}");
    assert!(text.contains("s-winner"), "{text}");
    // Both adopt events are stored; the fold names the winner and the loser.
    assert_eq!(f.rows(), 3);
    let all = f.list(None, true);
    assert_eq!(all["items"][0]["adopted_by"], "s-winner");
    assert_eq!(all["items"][0]["adopt_conflicts"][0]["session"], "s2");
    // An adopt that wins reads back as adopted (no race): the next item.
    let snap2 = f.snap("s5", &["next"]);
    let adopted = handoff_store::adopt_with(
        f.root(),
        &format!("{}:0", &snap2["event"].as_str().unwrap()[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(adopted["item"]["adopted_by"], "s2");
}

/// A drop that lost to an adopt landing in the gap is reported as a closed item, naming who.
#[test]
fn a_drop_that_lost_to_an_adopt_is_reported_closed() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish the gate"]);
    let event = snap["event"].as_str().unwrap();
    let project = project_of(&f);
    let rival = json!({
        "id": "cccc000000000002", "kind": "adopt", "session": "s-winner",
        "item": format!("{event}:0"), "recorded_at": "1",
    })
    .to_string();
    f.arm(
        2,
        Action::InjectThenForward(format!(
            "INSERT INTO project_handoffs VALUES ('{project}', 'cccc000000000002', '{rival}')"
        )),
    );
    let err = handoff_store::drop_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap_err();
    assert_eq!(
        message(err),
        format!("handoff_item_closed: {event}:0 is adopted by s-winner")
    );
}

/// The write landed but the re-read after it did not answer: not a plain failure (nothing is
/// unwritten) and not a success (whether it won is unknown).
#[test]
fn a_failed_reread_after_an_adopt_is_reported_as_unverified() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish the gate"]);
    let event = snap["event"].as_str().unwrap();
    // Post 1 is the read, 2 the insert, 3 the re-read.
    f.arm(3, Action::TimeoutOnly);
    let err = handoff_store::adopt_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap_err();
    let text = message(err);
    assert!(text.starts_with("handoff_adopt_unverified: "), "{text}");
    assert!(text.contains("cort handoff list --all"), "{text}");
    assert_eq!(f.rows(), 2, "the adopt event is in the database");
}

#[test]
fn a_failed_reread_after_a_drop_is_reported_as_unverified() {
    let f = Fixture::new();
    let snap = f.snap("s1", &["finish"]);
    let event = snap["event"].as_str().unwrap();
    f.arm(3, Action::TimeoutOnly);
    let err = handoff_store::drop_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        None,
        Some("s2".into()),
        None,
        &f.ledger,
    )
    .unwrap_err();
    let text = message(err);
    assert!(text.starts_with("handoff_drop_unverified: "), "{text}");
    assert!(text.contains("cort handoff list --all"), "{text}");
    assert_eq!(f.rows(), 2);
}

#[test]
fn alias_remove_refuses_to_separate_a_drop_from_its_item() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let f = Fixture::new();
    let snap = f.snap("s1", &["A"]);
    let event = snap["event"].as_str().unwrap();
    handoff_store::drop_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        None,
        Some("s2".into()),
        None,
        &f.ledger,
    )
    .unwrap();
    let rows = f.query("SELECT id FROM project_handoffs");
    let drop_id = rows
        .iter()
        .map(|r| r[0]["value"].as_str().unwrap())
        .find(|id| *id != event)
        .unwrap();
    f.query(&format!(
        "UPDATE project_handoffs SET project = '{old}' WHERE id = '{drop_id}'"
    ));
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let text = message(
        alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err(),
    );
    assert!(text.starts_with("alias_in_use"), "{text}");
    assert!(text.contains(&format!("{event}:0")), "{text}");
}

/// The insert's answer is lost and so is the read-back: the outcome is unknown and the error
/// carries the event id, so `cort handoff list --all` can settle it.
#[test]
fn an_unreadable_read_back_is_outcome_unknown_with_the_id() {
    let f = Fixture::new();
    f.list(None, false); // Provision first so the armed posts are read, insert, read-back.
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::TimeoutOnly);
    let err = handoff_store::snap_with(
        f.root(),
        SnapArgs {
            session: "s1".into(),
            items: vec![item("work")],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    match err {
        LedgerError::OutcomeUnknown { id, .. } => {
            assert_eq!(id.len(), 16);
            // It did land (the post was forwarded): the id is the stored row's.
            let rows = f.query("SELECT id FROM project_handoffs");
            assert_eq!(rows[0][0]["value"].as_str().unwrap(), id);
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
}

/// The lean list shows open snap items that carry probes and dates, and never the probe: the
/// probe is a shell command, stored for the probe runner and not for a row a script splits.
#[test]
fn lean_list_never_shows_the_probe_of_an_open_snap_item() {
    let f = Fixture::new();
    let mut probed = item("watch the fleet");
    probed.probe = Some("cort status --root . SECRETPROBE".into());
    probed.until = Some("2099-12-20".into());
    let mut second = item("second");
    second.probe = Some("echo SECRETPROBE2".into());
    f.snap_items("s1", vec![probed, second]);
    let list = f.list(None, false);
    // The JSON carries the probe (so the lean omission is the renderer's doing)...
    assert_eq!(
        list["items"][0]["probe"],
        "cort status --root . SECRETPROBE"
    );
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    // ...the lean rows do not.
    let lean = handoff_store::render_lean("list", &list);
    assert_eq!(lean.lines().count(), 2);
    assert!(!lean.contains("SECRETPROBE"), "{lean}");
    assert!(!lean.contains("cort status"), "{lean}");
    assert!(!lean.contains("2099-12-20"), "{lean}");
    for line in lean.lines() {
        assert_eq!(line.split('\t').count(), 5, "{line}");
        assert!(line.split('\t').all(|field| !field.is_empty()), "{line}");
    }
}

/// An alias must carry handoff events like any other row: counted by the empty check (the
/// existing test above has only handoff rows), and kept together by `alias remove`.
#[test]
fn alias_remove_refuses_to_separate_a_sessions_events_or_an_adopt_from_its_item() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    // A session whose snap stays and whose sleep moves to the other project id.
    let f = Fixture::new();
    f.snap("s1", &["A"]);
    let slept = f.sleep("s1", &[("A", "handed_over")]);
    let sleep_event = slept["event"].as_str().unwrap();
    f.query(&format!(
        "UPDATE project_handoffs SET project = '{old}' WHERE id = '{sleep_event}'"
    ));
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let err = alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err();
    let text = message(err);
    assert!(text.starts_with("alias_in_use"), "{text}");
    assert!(text.contains("session s1"), "{text}");

    // An adopt in one project, the event that wrote its item in the other.
    let f = Fixture::new();
    let snap = f.snap("s1", &["A"]);
    let event = snap["event"].as_str().unwrap();
    let adopted = handoff_store::adopt_with(
        f.root(),
        &format!("{}:0", &event[..8]),
        "s2",
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(adopted["item"]["adopted_by"], "s2");
    let adopt_event = f.query("SELECT id FROM project_handoffs WHERE id != 'x'");
    let adopt_id = adopt_event
        .iter()
        .map(|row| row[0]["value"].as_str().unwrap().to_string())
        .find(|id| id != event)
        .unwrap();
    f.query(&format!(
        "UPDATE project_handoffs SET project = '{old}' WHERE id = '{adopt_id}'"
    ));
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let err = alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err();
    let text = message(err);
    assert!(text.starts_with("alias_in_use"), "{text}");
    assert!(text.contains(&format!("{event}:0")), "{text}");

    // Everything on one side separates cleanly.
    let f = Fixture::new();
    f.snap("s1", &["A"]);
    f.query(&format!("UPDATE project_handoffs SET project = '{old}'"));
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    assert_eq!(ids_of(&f.list(None, false)).len(), 0);
}

#[test]
fn a_handoff_write_that_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    f.snap("s0", &["seed"]);
    let before = f.control.lock().unwrap().posts;
    // Post 1 reads, post 2 inserts; a read-back would be post 3.
    f.arm(2, Action::NeverSent);
    let error = handoff_store::snap_with(
        f.root(),
        SnapArgs {
            session: "s2".into(),
            items: vec![item("x")],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap_err();
    assert!(
        matches!(error, LedgerError::NotRecorded { .. }),
        "{error:?}"
    );
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
    assert_eq!(f.rows(), 1);
}

fn insert_event(f: &Fixture, project: &str, body: &Value) {
    let id = body["id"].as_str().unwrap();
    f.query(&format!(
        "INSERT INTO project_handoffs (project, id, body) VALUES ('{project}', '{id}', '{body}')"
    ));
}

fn seed_event(id: &str, session: &str, at: i64, note: Value) -> Value {
    let mut body = json!({
        "v": 1, "id": id, "kind": "seed", "role": "(none)", "session": session,
        "machine": "m", "recorded_at": at.to_string(), "items": [],
    });
    if !note.is_null() {
        body["note"] = note;
    }
    body
}

fn read_notes(f: &Fixture, sessions: &[&str]) -> Result<Value, LedgerError> {
    let sessions: Vec<String> = sessions.iter().map(|s| s.to_string()).collect();
    handoff_store::notes_with(&sessions, &f.ledger)
}

const T: i64 = 1_798_600_000_000_000_000;

#[test]
fn note_reads_the_newest_note_of_each_session_in_any_project_and_writes_nothing() {
    let f = Fixture::new();
    f.snap("other", &["unrelated"]);
    let old = json!({"doing": "old", "written_at_ns": T});
    let new = json!({"doing": "new", "waiting": ["x"], "promised": ["p"], "written_at_ns": T + 5});
    insert_event(&f, "p1", &seed_event("a1", "s1", T, old));
    insert_event(&f, "p2", &seed_event("a2", "s1", T + 5, new));
    let before = f.query("SELECT project, id, body FROM project_handoffs ORDER BY id");
    let posts = f.control.lock().unwrap().posts;
    let out = read_notes(&f, &["missing", "s1", "other"]).unwrap();
    assert_eq!(f.control.lock().unwrap().posts, posts + 1);
    assert_eq!(
        out["notes"],
        json!([
            {"session": "missing", "found": false},
            {"session": "s1", "found": true, "written_at": "2026-12-30T03:06:40Z",
             "doing": "new", "next": null, "waiting": ["x"]},
            {"session": "other", "found": false},
        ])
    );
    assert_eq!(
        f.query("SELECT project, id, body FROM project_handoffs ORDER BY id"),
        before
    );
}

#[test]
fn a_cleared_or_ended_session_has_no_current_note() {
    let f = Fixture::new();
    f.snap("other", &["unrelated"]);
    for (id, session) in [("b1", "cleared"), ("c1", "ended")] {
        let note = json!({"doing": "x", "written_at_ns": T});
        insert_event(&f, "p1", &seed_event(id, session, T, note));
    }
    insert_event(&f, "p1", &seed_event("b2", "cleared", T + 1, Value::Null));
    let mut sleep = seed_event("c2", "ended", T + 1, Value::Null);
    sleep["kind"] = json!("sleep");
    insert_event(&f, "p2", &sleep);
    let out = read_notes(&f, &["cleared", "ended"]).unwrap();
    assert_eq!(out["notes"][0]["found"], false, "{out}");
    assert_eq!(out["notes"][1]["found"], false, "{out}");
}

#[test]
fn a_note_that_cannot_be_read_is_an_error_never_not_found() {
    // A missing table is not created by a read.
    let empty = Fixture::new();
    assert!(read_notes(&empty, &["s1"]).is_err());
    assert!(empty
        .query("SELECT name FROM sqlite_master WHERE name = 'project_handoffs'")
        .is_empty());

    let f = Fixture::new();
    f.snap("other", &["unrelated"]);
    f.arm(1, Action::NeverSent);
    assert!(matches!(
        read_notes(&f, &["s1"]),
        Err(LedgerError::Remote(_))
    ));
    let good = json!({"doing": "older", "written_at_ns": T});
    insert_event(&f, "p1", &seed_event("d1", "s1", T, good));
    insert_event(
        &f,
        "p1",
        &seed_event("d2", "s1", T + 1, json!("not a note")),
    );
    let error = read_notes(&f, &["s1"]).unwrap_err();
    assert!(
        matches!(&error, LedgerError::Message(m) if m.contains("does not decode")),
        "{error:?}"
    );
}
