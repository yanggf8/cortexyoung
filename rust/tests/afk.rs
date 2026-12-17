//! `cort afk` (a1: table, fold, verbs, status JSON): the pure fold and prefix
//! rules, the store over the sqlite seam other memory tests use, and the real
//! binary over the file-backed seam (`CORT_TEST_WAKE_SQLITE_DB`).

use cort::afk::{self, EventKind, PresenceEvent, Status};
use cort::afk_store;
use cort::memory_store::{Ledger, LedgerError};
use cort::remote::{ErrorKind, RemoteError, SqliteTransport, Transport};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

/// 2100-01-01T00:00:00Z as ns since the epoch (clearly future).
fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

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

/// A `maybe_back` as the store writes it: its id names the period.
fn maybe_back_of(away_id: &str, at_ns: i128) -> PresenceEvent {
    event(&afk::maybe_back_id(away_id), EventKind::MaybeBack, at_ns)
}

#[test]
fn fold_maybe_back_only_of_the_newest_away_and_only_while_afk() {
    // Another period's maybe_back, and one after a later back, change nothing.
    let mut away = event("a1", EventKind::Away, 100);
    away.until_ns = Some(1_000);
    let before = maybe_back_of("a0", 50);
    let after = maybe_back_of("a1", 150);
    let status = afk::fold(vec![before.clone(), after.clone(), away.clone()], 200);
    assert!(status.afk);
    assert_eq!(status.maybe_back_at, Some(150));

    // Only another period's maybe_back: no maybe_back_at at all.
    let status = afk::fold(vec![before, away.clone()], 200);
    assert!(status.afk);
    assert_eq!(status.maybe_back_at, None);

    let back = event("b1", EventKind::Back, 300);
    let status = afk::fold(vec![away, after.clone(), back], 400);
    assert!(!status.afk);
    assert_eq!(status.maybe_back_at, None);

    // A child of period a0 that passed its check, stalled, and wrote after a1 began: the later
    // clock does not make it a1's, and a1's own still counts.
    let stalled = maybe_back_of("a0", 190);
    let status = afk::fold(
        vec![event("a1", EventKind::Away, 100), stalled.clone()],
        200,
    );
    assert_eq!(status.maybe_back_at, None);
    let status = afk::fold(vec![event("a1", EventKind::Away, 100), after, stalled], 200);
    assert_eq!(status.maybe_back_at, Some(150));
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
fn fold_newest_state_is_by_time_not_by_row_order() {
    // The newest away sits FIRST in the vector, an older back LAST: taking the
    // last row instead of the newest by time would read present.
    let status = afk::fold(
        vec![
            event("a2", EventKind::Away, 200),
            event("b1", EventKind::Back, 100),
        ],
        300,
    );
    assert!(status.afk, "{status:?}");
    assert_eq!(status.since, Some(200));

    // And the mirror: the newest back first, an older away last.
    let status = afk::fold(
        vec![
            event("b2", EventKind::Back, 300),
            event("a1", EventKind::Away, 100),
        ],
        400,
    );
    assert!(!status.afk, "{status:?}");
}

#[test]
fn fold_maybe_back_before_the_newest_away_is_ignored() {
    // away -> maybe_back -> away again: the maybe_back belongs to the first
    // AFK period, so the second away starts with no maybe_back_at. ("After
    // any away" instead of "after the newest away" would report 150.)
    let mut newest = event("a2", EventKind::Away, 200);
    newest.until_ns = Some(1_000);
    let status = afk::fold(
        vec![
            event("a1", EventKind::Away, 100),
            maybe_back_of("a1", 150),
            newest,
        ],
        300,
    );
    assert!(status.afk);
    assert_eq!(status.since, Some(200));
    assert_eq!(status.maybe_back_at, None);

    // A maybe_back after that newest away counts again.
    let status = afk::fold(
        vec![
            event("a1", EventKind::Away, 100),
            maybe_back_of("a1", 150),
            event("a2", EventKind::Away, 200),
            maybe_back_of("a2", 250),
        ],
        300,
    );
    assert_eq!(status.maybe_back_at, Some(250));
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
        state_at: None,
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

#[derive(Clone)]
enum Action {
    /// Forward the post (so it commits), then lose the answer as a timeout.
    ForwardThenTimeout,
    /// Lose the answer as a timeout without forwarding: nothing lands.
    TimeoutOnly,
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

impl Wrapped {
    fn failed(&self, status: u16, url: &str, body: &[u8], headers: &[(&str, &str)]) -> RemoteError {
        let transport = SqliteTransport::new().unwrap();
        transport.fail_next_status(status);
        transport.post(url, body, headers).unwrap_err()
    }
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
                Err(self.failed(504, url, body, headers))
            }
            Some(Action::TimeoutOnly) => Err(self.failed(504, url, body, headers)),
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
}

impl Fixture {
    fn new() -> Self {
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
        Fixture {
            _temp: tempfile::tempdir().unwrap(),
            ledger,
            inner,
            control,
        }
    }

    /// Fail the `offset`-th ledger post from now (1 = the next one).
    fn arm(&self, offset: usize, action: Action) {
        let mut control = self.control.lock().unwrap();
        let post = control.posts + offset;
        control.next.push((post, action));
    }

    fn posts(&self) -> usize {
        self.control.lock().unwrap().posts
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
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_id = on.away_id.clone().unwrap();
    let written =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id)
            .unwrap();
    assert!(!written.period_over);
    let status = written.status;
    assert!(status.afk);
    assert!(status.maybe_back_at.is_some());
    assert!(status.payload()["maybe_back_at"].is_string());

    // Once per AFK period: a second maybe-back writes nothing.
    let again =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "def456", &away_id)
            .unwrap()
            .status;
    assert_eq!(again.maybe_back_at, status.maybe_back_at);
    assert_eq!(fx.count("maybe_back"), 1);

    // After `back`, the maybe-back is history: present reports null.
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    assert_present(&afk_store::status_with(&fx.ledger).unwrap().payload());
}

#[test]
fn store_maybe_back_while_present_writes_nothing() {
    // The hook's snapshot can be minutes stale: when the database says present (never AFK, or
    // back already), a maybe-back is not written and the period is over for the caller.
    let fx = Fixture::new();
    let written = afk_store::maybe_back_with(
        &fx.ledger,
        Some("s1"),
        Some("codex"),
        "abc123",
        "away000000000001",
    )
    .unwrap();
    assert!(written.period_over);
    assert!(!written.status.afk);
    assert_eq!(fx.count("maybe_back"), 0);

    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_id = on.away_id.clone().unwrap();
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    let written =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "def456", &away_id)
            .unwrap();
    assert!(written.period_over);
    assert_eq!(fx.count("maybe_back"), 0);
}

#[test]
fn store_a_delayed_child_of_period_a_writes_nothing_into_period_b() {
    // Fix2 §4: the child's away id travels with it. A child spawned in period A that runs
    // after `off` and a new `on` records nothing and leaves B's slot free.
    let fx = Fixture::new();
    let a = afk_store::on_with(&fx.ledger, "out a", None, None, None, None).unwrap();
    let away_a = a.away_id.clone().unwrap();
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    let b = afk_store::on_with(&fx.ledger, "out b", None, None, None, None).unwrap();
    let away_b = b.away_id.clone().unwrap();
    assert_ne!(away_a, away_b);

    let stale =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_a)
            .unwrap();
    assert!(stale.period_over);
    assert!(stale.status.afk);
    assert_eq!(stale.status.away_id.as_deref(), Some(away_b.as_str()));
    assert_eq!(stale.status.maybe_back_at, None, "B was not written into");
    assert_eq!(fx.count("maybe_back"), 0);

    // B's own child still records, once.
    let fresh =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_b)
            .unwrap();
    assert!(!fresh.period_over);
    assert!(fresh.status.maybe_back_at.is_some());
    assert_eq!(fx.count("maybe_back"), 1);
}

#[test]
fn store_unknown_kind_row_is_ignored_by_status() {
    let fx = Fixture::new();
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    // Newer than the away by construction (2100, not a 2000-era stamp): if the
    // unknown word mapped to `back` this read would be present, and if it
    // mapped to anything stateful `since`/`maybe_back_at` would move.
    fx.insert_row("future99", "written_by_newer_cort", FUTURE_NS);
    let status = afk_store::status_with(&fx.ledger).unwrap();
    assert!(status.afk, "{status:?}");
    assert_eq!(status.since, on.since, "{status:?}");
    assert_eq!(status.maybe_back_at, None, "{status:?}");
}

#[test]
fn store_newest_state_is_by_time_not_by_insertion_order() {
    // Inserted away-first, older back second: the back is the last row read
    // back but the away is newest by time, so the state is AFK. (Rows have no
    // ORDER BY; the fold must order them.)
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    fx.insert_row("a-future", "away", FUTURE_NS);
    fx.insert_row("b-past", "back", PAST_NS);
    let status = afk_store::status_with(&fx.ledger).unwrap();
    assert!(status.afk, "{status:?}");
    assert_eq!(status.since, Some(FUTURE_NS));

    // The mirror, on a fresh database: newer back first, older away last.
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap();
    fx.insert_row("b-future", "back", FUTURE_NS);
    fx.insert_row("a-past", "away", PAST_NS);
    let status = afk_store::status_with(&fx.ledger).unwrap();
    assert!(!status.afk, "{status:?}");
}

#[test]
fn store_writes_after_a_future_prior_are_stamped_after_it() {
    // Clock skew within the cap (NUC #8653): a prior row stamped 5 minutes
    // ahead (a faster machine's clock). Every write must land strictly after
    // the newest prior state event, or the fold keeps reporting the prior
    // state while the verb says `ok`.
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    let ahead = now_ns() + 5 * 60 * 1_000_000_000;
    fx.insert_row("a-ahead", "away", ahead);

    let back_at = |fx: &Fixture| {
        let rows = fx.query("SELECT at_ns FROM supervisor_presence WHERE kind = 'back'");
        let text = rows[0][0]["value"].as_str().unwrap();
        text.parse::<i128>().unwrap()
    };

    // `off`: back at ahead+1, and the fold really goes present.
    let status = afk_store::off_with(&fx.ledger, "back now", None, None).unwrap();
    assert!(!status.afk, "{status:?}");
    assert_eq!(back_at(&fx), ahead + 1);

    // `on`: away at ahead+2 (after that back), and `since` says so.
    let status = afk_store::on_with(&fx.ledger, "out again", None, None, None, None).unwrap();
    assert!(status.afk, "{status:?}");
    assert_eq!(status.since, Some(ahead + 2));
    let away_id = status.away_id.clone().unwrap();

    // `maybe_back`: at ahead+3, after the newest away, so it counts.
    let status =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id)
            .unwrap()
            .status;
    assert!(status.afk, "{status:?}");
    assert_eq!(status.maybe_back_at, Some(ahead + 3));
}

#[test]
fn store_a_prior_past_the_skew_cap_is_not_followed() {
    // NUC #8653: a newest event more than 10 minutes ahead is not followed,
    // or one bad clock pushes every later stamp into its future.
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap();
    fx.insert_row("a-future", "away", FUTURE_NS);
    let before = now_ns();
    afk_store::off_with(&fx.ledger, "back now", None, None).unwrap();
    let rows = fx.query("SELECT at_ns FROM supervisor_presence WHERE kind = 'back'");
    let back = rows[0][0]["value"]
        .as_str()
        .unwrap()
        .parse::<i128>()
        .unwrap();
    assert!(
        back >= before && back < before + 60 * 1_000_000_000,
        "{back}"
    );
}

#[test]
fn store_maybe_back_dedupes_in_the_database_by_the_away_id() {
    // Two concurrent hooks both read "AFK, no maybe_back yet" and both write.
    // Simulated deterministically: after the first writer's row lands, its
    // stamp is moved before the away, which is what the loser saw at read
    // time (no maybe_back) — while the row itself is already in the database
    // for the loser's INSERT to collide with. The loser's stamp is still
    // floored after the away, so only the away-derived id can dedupe it: an
    // id that also mixed in the prompt hash or the stamp would land a 2nd row.
    let fx = Fixture::new();
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_at = on.since.unwrap();
    let away_id = on.away_id.clone().unwrap();
    afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id).unwrap();
    assert_eq!(fx.count("maybe_back"), 1);
    fx.query(&format!(
        "UPDATE supervisor_presence SET at_ns = {} WHERE kind = 'maybe_back'",
        away_at - 1
    ));

    let status = afk_store::maybe_back_with(
        &fx.ledger,
        Some("s2"),
        Some("claude-code"),
        "def456",
        &away_id,
    )
    .unwrap()
    .status;
    assert!(status.afk, "{status:?}");
    assert_eq!(fx.count("maybe_back"), 1, "the loser wrote nothing");
    // The winner's row is under the away now, so the rewritten stamp is the
    // one the fold reports — the call still answers from the folded state.
    assert!(status.maybe_back_at.is_some(), "{status:?}");
}

/// Count rows by a literal id, the way `Fixture::count` counts by kind.
fn count_id(fx: &Fixture, id: &str) -> i64 {
    let rows = fx.query(&format!(
        "SELECT COUNT(*) FROM supervisor_presence WHERE id = '{id}'"
    ));
    rows.first()
        .and_then(|row| row.as_array())
        .and_then(|cells| cells.first())
        .and_then(|cell| cell["value"].as_str())
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1)
}

#[test]
fn store_back_dot_after_maybe_back_clears_the_period_and_reads_back_present() {
    // #27: the weak signal recorded first never latches the explicit one out.
    let fx = Fixture::new();
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_id = on.away_id.clone().unwrap();
    afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id).unwrap();
    assert_eq!(fx.count("maybe_back"), 1);

    let written =
        afk_store::back_for_period_with(&fx.ledger, Some("s1"), Some("codex"), "def456", &away_id)
            .unwrap();
    assert!(!written.period_over && written.wrote);
    assert!(!written.status.afk, "{:?}", written.status);
    // The success read back agrees: the fleet reads present, not just this call.
    assert!(!afk_store::status_with(&fx.ledger).unwrap().afk);
    assert_eq!(fx.count("back"), 1);
    // Quote, session, harness and prompt sha are preserved on the one row.
    let rows = fx.query(
        "SELECT id, quote, session, harness, prompt_sha256 \
         FROM supervisor_presence WHERE kind = 'back'",
    );
    let cells: Vec<String> = rows[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|cell| cell["value"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        cells,
        vec![
            afk::back_dot_id(&away_id),
            ".".to_string(),
            "s1".to_string(),
            "codex".to_string(),
            "def456".to_string(),
        ]
    );
}

#[test]
fn store_back_dot_duplicate_is_one_row_across_machines() {
    // Another machine's `.` landed the deterministic row first (stamped after
    // the away, as a real writer's is): this call writes nothing more, and the
    // period reads present with exactly one `back` row.
    let fx = Fixture::new();
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_id = on.away_id.clone().unwrap();
    let first =
        afk_store::back_for_period_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id)
            .unwrap();
    assert!(first.wrote && !first.status.afk);
    let again = afk_store::back_for_period_with(
        &fx.ledger,
        Some("s2"),
        Some("claude-code"),
        "def456",
        &away_id,
    )
    .unwrap();
    assert!(again.period_over && !again.wrote && !again.status.afk);
    assert_eq!(fx.count("back"), 1);
    assert_eq!(count_id(&fx, &afk::back_dot_id(&away_id)), 1);
}

#[test]
fn store_back_dot_read_back_still_afk_is_outcome_unknown_for_the_period_id() {
    // Acceptance: success is never reported while the read-back still reads AFK for the
    // same period. A newest away stamped past the 10-minute skew cap cannot be floored,
    // so the `back` lands stamped now — older than that away — and the read-back still
    // folds AFK: an explicit OutcomeUnknown naming the deterministic id (retryable by id;
    // the retry dedupes on the same id).
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    fx.insert_row("a-future", "away", FUTURE_NS);
    let error = afk_store::back_for_period_with(
        &fx.ledger,
        Some("s1"),
        Some("codex"),
        "abc123",
        "a-future",
    )
    .unwrap_err();
    match &error {
        LedgerError::OutcomeUnknown { id, .. } => {
            assert_eq!(id, &afk::back_dot_id("a-future"), "{error:?}");
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    assert_eq!(
        fx.count("back"),
        1,
        "the write landed; only its effect is unread"
    );
}

#[test]
fn store_back_dot_while_present_and_after_back_writes_nothing() {
    let fx = Fixture::new();
    let written = afk_store::back_for_period_with(
        &fx.ledger,
        Some("s1"),
        Some("codex"),
        "abc123",
        "away000000000001",
    )
    .unwrap();
    assert!(written.period_over && !written.wrote && !written.status.afk);
    assert_eq!(fx.count("back"), 0);

    // Already back by `off`: a late `.` for that period writes nothing either.
    let on = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let away_id = on.away_id.clone().unwrap();
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    let written =
        afk_store::back_for_period_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_id)
            .unwrap();
    assert!(written.period_over && !written.status.afk);
    assert_eq!(count_id(&fx, &afk::back_dot_id(&away_id)), 0);
}

#[test]
fn store_a_delayed_back_dot_of_period_a_does_not_clear_period_b() {
    let fx = Fixture::new();
    let a = afk_store::on_with(&fx.ledger, "out a", None, None, None, None).unwrap();
    let away_a = a.away_id.clone().unwrap();
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    let b = afk_store::on_with(&fx.ledger, "out b", None, None, None, None).unwrap();
    let away_b = b.away_id.clone().unwrap();
    assert_ne!(away_a, away_b);

    let stale =
        afk_store::back_for_period_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_a)
            .unwrap();
    assert!(stale.period_over && !stale.wrote);
    assert!(
        stale.status.afk,
        "period B is untouched: {:?}",
        stale.status
    );
    assert_eq!(stale.status.away_id.as_deref(), Some(away_b.as_str()));
    assert_eq!(count_id(&fx, &afk::back_dot_id(&away_a)), 0);

    // B's own `.` still clears B.
    let fresh =
        afk_store::back_for_period_with(&fx.ledger, Some("s1"), Some("codex"), "abc123", &away_b)
            .unwrap();
    assert!(!fresh.period_over && fresh.wrote && !fresh.status.afk);
    assert_eq!(count_id(&fx, &afk::back_dot_id(&away_b)), 1);
}

#[test]
fn store_corrupt_until_ns_is_an_error_not_no_time_given() {
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    fx.query(
        "INSERT INTO supervisor_presence VALUES \
         ('a1', 'away', 100, 'not-a-time', NULL, NULL, NULL, NULL, NULL, NULL)",
    );
    let error = afk_store::status_with(&fx.ledger).unwrap_err();
    match &error {
        LedgerError::Message(message) => {
            assert!(message.contains("invalid"), "{message}");
        }
        other => panic!("expected an invalid-row Message, got {other:?}"),
    }
}

#[test]
fn store_status_read_failure_is_an_error_not_present() {
    // Through Wrapped: the next post (the SELECT) is lost as a timeout.
    // status_with must Err — the variant `cmd_afk` maps to exit 1 error JSON —
    // never a folded "present" from an unread database (spec §3/§8).
    let fx = Fixture::new();
    assert_present(&afk_store::status_with(&fx.ledger).unwrap().payload());
    fx.arm(1, Action::TimeoutOnly);
    let error = afk_store::status_with(&fx.ledger).unwrap_err();
    assert!(
        matches!(error, LedgerError::Remote(ErrorKind::Timeout)),
        "{error:?}"
    );
    // The failure was the transport's, not the data's: the next read answers.
    assert_present(&afk_store::status_with(&fx.ledger).unwrap().payload());
}

#[test]
fn store_write_never_sent_is_not_recorded_and_writes_nothing() {
    // Read (post 1) succeeds; the insert (post 2) never leaves the process.
    // No read-back settles it: the answer is NotRecorded, the variant
    // `afk_error` maps to `memory_not_recorded`, and no row lands.
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    let before = fx.posts();
    fx.arm(2, Action::NeverSent);
    let error = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap_err();
    assert!(
        matches!(
            error,
            LedgerError::NotRecorded {
                kind: ErrorKind::Unreachable
            }
        ),
        "{error:?}"
    );
    assert_eq!(fx.posts(), before + 2, "read + insert, no read-back");
    assert_eq!(fx.count("away"), 0);
}

#[test]
fn store_write_lost_answer_and_lost_read_back_is_outcome_unknown() {
    // The insert (post 2) lands but its answer is lost as a timeout; the
    // read-back (post 3) settling it is lost too. The client cannot know, so
    // the answer is OutcomeUnknown — the variant `afk_error` maps to
    // `memory_outcome_unknown` — with the event id, never NotRecorded.
    let fx = Fixture::new();
    afk_store::status_with(&fx.ledger).unwrap(); // creates the table
    let before = fx.posts();
    fx.arm(2, Action::ForwardThenTimeout);
    fx.arm(3, Action::TimeoutOnly);
    let error = afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap_err();
    match &error {
        LedgerError::OutcomeUnknown { id, kind, .. } => {
            assert!(!id.is_empty(), "{error:?}");
            assert_eq!(*kind, ErrorKind::Timeout);
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    assert_eq!(fx.posts(), before + 3, "read + insert + read-back");
    assert_eq!(
        fx.count("away"),
        1,
        "the insert did land; only its answer was lost"
    );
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

// ---- a2: hook line, presence read tags, snapshot ----

const HOUR_NS: i128 = 3_600_000_000_000;

fn away_status(at_ns: i128, until_ns: Option<i128>, now_ns: i128) -> Status {
    let mut away = event("away000000000001", EventKind::Away, at_ns);
    away.until_ns = until_ns;
    afk::fold(vec![away], now_ns)
}

#[test]
fn hook_line_prints_only_while_afk_in_all_three_until_forms() {
    let at = 1_700_000_000_000_000_000;
    let suffix = ": file questions with cort question add, do not open a questionnaire, do not stop and wait.";
    // Present: nothing prints.
    assert_eq!(afk::fold(vec![], at).hook_line(), None);
    // Until in the future.
    let line = away_status(at, Some(at + HOUR_NS), at + 60)
        .hook_line()
        .unwrap();
    assert!(line.starts_with("supervisor AFK since "), "{line}");
    assert!(line.contains(" (until "), "{line}");
    assert!(!line.contains("overdue"), "{line}");
    assert!(line.ends_with(suffix), "{line}");
    // Until in the past: overdue, and the clock time is not printed.
    let line = away_status(at, Some(at - HOUR_NS), at + 60)
        .hook_line()
        .unwrap();
    assert!(line.contains(" (overdue)"), "{line}");
    assert!(line.ends_with(suffix), "{line}");
    // No until given.
    let line = away_status(at, None, at + 60).hook_line().unwrap();
    assert!(line.contains(" (no time given)"), "{line}");
    assert!(line.ends_with(suffix), "{line}");
}

#[test]
fn presence_read_tags_and_lines_cover_dropped_and_unknown() {
    let at = 1_700_000_000_000_000_000;
    let afk_read = afk::PresenceRead::Known(away_status(at, None, at));
    assert_eq!(afk_read.tag(), "afk");
    assert!(afk_read
        .line()
        .unwrap()
        .starts_with("supervisor AFK since "));

    let present = afk::PresenceRead::Known(afk::fold(vec![], at));
    assert_eq!(present.tag(), "present");
    assert_eq!(present.line(), None);

    let dropped = afk::PresenceRead::Dropped;
    assert_eq!(dropped.tag(), "dropped");
    assert_eq!(dropped.line(), None);

    let unknown = afk::PresenceRead::Unknown("invalid presence row");
    assert_eq!(unknown.tag(), "unknown");
    assert_eq!(
        unknown.line().as_deref(),
        Some("supervisor: unknown (invalid presence row)")
    );

    // An undecodable stored row is unknown, never the last state seen.
    let bad = afk::PresenceRead::from_rows(&[vec![cort::remote::Cell::Null]], at);
    assert_eq!(bad, unknown);
}

#[test]
fn snapshot_write_read_round_trip_and_reader_rules() {
    use cort::afk_snapshot::{self, Read};
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    let at = 1_700_000_000_000_000_000;

    // Missing is unknown.
    assert_eq!(afk_snapshot::read(&dir, at), Read::Unknown);

    let status = away_status(at, Some(at + HOUR_NS), at);
    afk_snapshot::write(&dir, &status, at).unwrap();
    let known = match afk_snapshot::read(&dir, at + 60) {
        Read::Known(snapshot) => snapshot,
        other => panic!("expected known snapshot, got {other:?}"),
    };
    assert!(known.afk);
    assert_eq!(known.since, Some(at));
    assert_eq!(known.until, Some(at + HOUR_NS));
    assert_eq!(known.away_id.as_deref(), Some("away000000000001"));
    assert_eq!(known.maybe_back_at, None);
    assert_eq!(known.read_at_ns, at);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(dir.join("afk-snapshot.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(file_mode & 0o777, 0o600, "snapshot file mode");
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "snapshot dir mode");
    }

    // Older than ten minutes is stale; exactly at the bound is not.
    assert_eq!(afk_snapshot::STALE_AFTER_NS, 600_000_000_000);
    assert_eq!(
        afk_snapshot::read(&dir, at + 600_000_000_000),
        Read::Known(known.clone())
    );
    assert_eq!(afk_snapshot::read(&dir, at + 600_000_000_001), Read::Stale);
    // A read timestamp in the future is stale too, never trusted.
    assert_eq!(afk_snapshot::read(&dir, at - 1), Read::Stale);

    // Undecodable bytes are unknown, not stale and not the last state seen.
    fs::write(dir.join("afk-snapshot.json"), b"not json").unwrap();
    assert_eq!(afk_snapshot::read(&dir, at), Read::Unknown);

    // An AFK snapshot without its away id cannot be deduped by a3: unknown.
    fs::write(
        dir.join("afk-snapshot.json"),
        json!({"afk":true,"since":at,"until":null,"away_id":null,"maybe_back_at":null,"read_at_ns":at})
            .to_string(),
    )
    .unwrap();
    assert_eq!(afk_snapshot::read(&dir, at), Read::Unknown);
}

#[test]
fn failed_presence_reads_never_write_a_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    afk::PresenceRead::Dropped.persist(&dir, 1_700_000_000_000_000_000);
    afk::PresenceRead::Unknown("invalid presence row").persist(&dir, 1_700_000_000_000_000_000);
    assert!(
        !dir.join("afk-snapshot.json").exists(),
        "a dropped or unknown read wrote a snapshot"
    );
    // A known present read writes one: afk=false, no away id.
    afk::PresenceRead::Known(afk::fold(vec![], 0)).persist(&dir, 1_700_000_000_000_000_000);
    match cort::afk_snapshot::read(&dir, 1_700_000_000_000_000_000) {
        cort::afk_snapshot::Read::Known(snapshot) => {
            assert!(!snapshot.afk);
            assert_eq!(snapshot.away_id, None);
        }
        other => panic!("expected known present snapshot, got {other:?}"),
    }
}

#[test]
fn cli_afk_verbs_write_the_snapshot_and_a_failed_verb_does_not() {
    use cort::afk_snapshot::{self, Read};
    let bin = Bin::new(true);
    let snapshot = bin.data.join("afk-snapshot.json");

    // A refused verb writes nothing.
    bin.err_json(&["afk", "on"], true);
    assert!(!snapshot.exists(), "failed verb wrote a snapshot");

    bin.ok_json(&["afk", "on", "--quote", "gone to lunch"]);
    match afk_snapshot::read(&bin.data, now_ns()) {
        Read::Known(s) => {
            assert!(s.afk, "{s:?}");
            assert!(s.away_id.is_some(), "{s:?}");
        }
        other => panic!("after afk on: {other:?}"),
    }

    bin.ok_json(&["afk", "off", "--quote", "back now"]);
    match afk_snapshot::read(&bin.data, now_ns()) {
        Read::Known(s) => assert!(!s.afk, "{s:?}"),
        other => panic!("after afk off: {other:?}"),
    }

    // The status read is a writer too.
    fs::remove_file(&snapshot).unwrap();
    bin.ok_json(&["afk", "status"]);
    assert!(snapshot.exists(), "afk status wrote no snapshot");
}

#[test]
fn renew_background_kick_refreshes_the_snapshot_and_stays_silent() {
    use cort::afk_snapshot::{self, Read};
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    let snapshot = bin.data.join("afk-snapshot.json");
    fs::remove_file(&snapshot).unwrap();
    let out = bin.run(&["role", "renew", "--background"], true);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "background renew printed"
    );
    match afk_snapshot::read(&bin.data, now_ns()) {
        Read::Known(s) => assert!(s.afk, "{s:?}"),
        other => panic!("after renew --background: {other:?}"),
    }
}

#[test]
fn renew_background_with_no_readable_presence_writes_no_snapshot() {
    let bin = Bin::new(false);
    let out = bin.run(&["role", "renew", "--background"], false);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    assert!(
        !bin.data.join("afk-snapshot.json").exists(),
        "a failed presence read wrote a snapshot"
    );
}

#[test]
fn a_slower_earlier_read_never_replaces_a_newer_snapshot() {
    use cort::afk_snapshot::{self, Read};
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    let now = now_ns();
    afk_snapshot::write(
        &dir,
        &away_status(now - 2_000_000, None, now),
        now - 1_000_000,
    )
    .unwrap();

    // A present read that started before the away landed arrives last.
    afk_snapshot::write(&dir, &afk::fold(vec![], now), now - 5_000_000).unwrap();
    match afk_snapshot::read(&dir, now_ns()) {
        Read::Known(s) => {
            assert!(s.afk, "the older read replaced the newer one: {s:?}");
            assert_eq!(s.read_at_ns, now - 1_000_000);
        }
        other => panic!("expected the newer snapshot, got {other:?}"),
    }

    // A read that is newer still replaces it.
    afk_snapshot::write(&dir, &away_then_back(now - 2_000_000, Some(now), None), now).unwrap();
    assert!(matches!(afk_snapshot::read(&dir, now_ns()), Read::Known(s) if !s.afk));
}

#[test]
fn a_snapshot_stamped_in_the_future_never_blocks_a_write() {
    use cort::afk_snapshot::{self, Read};
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    let now = now_ns();
    afk_snapshot::write(&dir, &away_status(now, None, now), now + HOUR_NS).unwrap();
    afk_snapshot::write(&dir, &afk::fold(vec![], now), now).unwrap();
    match afk_snapshot::read(&dir, now_ns()) {
        Read::Known(s) => assert!(!s.afk && s.read_at_ns == now, "{s:?}"),
        other => panic!("expected the write to land, got {other:?}"),
    }
}

// ---- a3: not-a-return classification (§11) ----

/// Intercepted 2026-12-11 on mgpu: a cross-session `SendMessage` as `UserPromptSubmit` sees it.
const CROSS_SESSION: &str = "<cross-session-message from=\"uds:/run/user/1000/cc-socks/10244.sock\" from-name=\"cortgpu\" from-mode=\"prompting\">\nhello\n</cross-session-message>";

fn not_a_return(text: &str) {
    assert_eq!(
        afk::return_kind(text),
        afk::PromptKind::NotAReturn,
        "{text}"
    );
    assert_eq!(
        afk::return_kind(&format!(" \n\t{text}")),
        afk::PromptKind::NotAReturn,
        "leading whitespace: {text}"
    );
}

/// Reconstructed 2026-12-18 from a `maybe_back` row's `prompt_sha256` (i514400RTX4060Ti, session
/// 55e37152, 2026-12-17T16:43:58Z): the SHA-256 the hook stored matches this shape exactly and
/// not the transcript's text, which adds an `Another Claude session sent a message:` line above
/// it. A background subagent's hand-back as `UserPromptSubmit` sees it (#35).
const SUBAGENT_HANDBACK: &str = "<agent-message from=\"ac91c751b0afaf95b\">\n[Subagent hand-back] The text below is the final report of a subagent this session delegated to.\n  # report\n</agent-message>";

#[test]
fn a_subagent_hand_back_is_not_a_return() {
    not_a_return(SUBAGENT_HANDBACK);
}

#[test]
fn typed_text_that_merely_mentions_an_agent_message_is_still_a_return() {
    assert_eq!(
        afk::return_kind("what does <agent-message> mean?"),
        afk::PromptKind::Return
    );
}

/// The accepted cost, the same as `/loop`'s: a supervisor whose own prompt *starts* with the
/// tag is not counted as back. Nobody types it as the first characters by hand.
#[test]
fn typed_text_that_starts_with_the_tag_is_not_counted() {
    not_a_return("<agent-message> is what?");
}

#[test]
fn claudecat_wake_prefix_is_not_a_return() {
    not_a_return("[claudecat wake] new messages on the board");
}

#[test]
fn nuc_wake_prefix_is_not_a_return() {
    not_a_return("[NUC wake] check the board");
}

#[test]
fn task_notification_is_not_a_return() {
    not_a_return("<task-notification>\n<task-id>b1</task-id>\n</task-notification>");
}

#[test]
fn system_notification_wrapper_is_not_a_return() {
    not_a_return("[SYSTEM NOTIFICATION - NOT USER INPUT]\n<task-notification></task-notification>");
}

#[test]
fn loop_replay_is_not_a_return() {
    not_a_return("/loop 5m check the build");
}

#[test]
fn cross_session_message_is_not_a_return() {
    not_a_return(CROSS_SESSION);
}

#[test]
fn typed_text_is_a_return_and_empty_text_never_is() {
    use afk::PromptKind;
    assert_eq!(afk::return_kind("I am back"), PromptKind::Return);
    assert_eq!(
        afk::return_kind("what does /loop do"),
        PromptKind::Return,
        "only a prefix excludes"
    );
    assert_eq!(afk::return_kind(""), PromptKind::NoText);
    assert_eq!(afk::return_kind(" \n\t "), PromptKind::NoText);
}

#[test]
fn a_lone_halfwidth_dot_is_an_explicit_return_and_nothing_like_it_is() {
    use afk::PromptKind;
    // #27: trimmed at both ends, exactly one halfwidth full stop.
    for text in [".", " . ", "\t.\n", "  .  "] {
        assert_eq!(
            afk::return_kind(text),
            PromptKind::ExplicitReturn,
            "{text:?}"
        );
    }
    // Near misses stay ordinary returns: doubled, punctuated, fullwidth,
    // trailing text, and a quoted dot.
    for text in ["..", ".?", "。.", "x.", ". x", "> .", "I am back."] {
        assert_eq!(afk::return_kind(text), PromptKind::Return, "{text:?}");
    }
    // A wrapped or machine-prefixed dot is never explicit.
    for text in [
        "[NUC wake] .",
        "[claudecat wake] .",
        "<task-notification>\n.",
        "/loop .",
    ] {
        assert_eq!(afk::return_kind(text), PromptKind::NotAReturn, "{text:?}");
    }
    assert_eq!(afk::return_kind(""), PromptKind::NoText);
    assert_eq!(afk::return_kind("  \n "), PromptKind::NoText);
    // The period ids are namespaced apart from each other.
    assert_ne!(
        afk::back_dot_id("away000000000001"),
        afk::maybe_back_id("away000000000001")
    );
    assert_eq!(
        afk::back_dot_id("away000000000001"),
        afk::back_dot_id("away000000000001"),
        "derived from the away alone: every machine derives the same id"
    );
}

// ---- a3: the snapshot is ordered by the newest state event first ----

fn away_then_back(away_at: i128, back_at: Option<i128>, maybe_at: Option<i128>) -> Status {
    let mut events = vec![event("away000000000001", EventKind::Away, away_at)];
    if let Some(at) = maybe_at {
        events.push(maybe_back_of("away000000000001", at));
    }
    if let Some(at) = back_at {
        events.push(event("back000000000001", EventKind::Back, at));
    }
    afk::fold(events, now_ns())
}

fn known(dir: &std::path::Path) -> cort::afk_snapshot::Snapshot {
    match cort::afk_snapshot::read(dir, now_ns()) {
        cort::afk_snapshot::Read::Known(s) => s,
        other => panic!("expected a known snapshot, got {other:?}"),
    }
}

#[test]
fn a_late_on_answer_never_replaces_a_newer_off() {
    let temp = tempfile::tempdir().unwrap();
    let now = now_ns();
    let off = away_then_back(100, Some(200), None);
    cort::afk_snapshot::write(temp.path(), &off, now - 1_000_000).unwrap();
    // `on` committed first, but its answer arrived late, so it stamps later.
    let on = away_then_back(100, None, None);
    cort::afk_snapshot::write(temp.path(), &on, now).unwrap();
    assert!(!known(temp.path()).afk);
    // The newer event wins whatever the clocks say.
    let temp = tempfile::tempdir().unwrap();
    cort::afk_snapshot::write(temp.path(), &on, now).unwrap();
    cort::afk_snapshot::write(temp.path(), &off, now - 1_000_000).unwrap();
    assert!(!known(temp.path()).afk);
}

#[test]
fn the_same_event_refreshes_the_stamp_and_maybe_back_at() {
    let temp = tempfile::tempdir().unwrap();
    let now = now_ns();
    let first = away_then_back(100, None, None);
    cort::afk_snapshot::write(temp.path(), &first, now - 5_000_000).unwrap();
    let again = away_then_back(100, None, Some(150));
    cort::afk_snapshot::write(temp.path(), &again, now - 1_000_000).unwrap();
    let s = known(temp.path());
    assert_eq!(
        (s.read_at_ns, s.maybe_back_at),
        (now - 1_000_000, Some(150))
    );
    cort::afk_snapshot::write(temp.path(), &first, now - 3_000_000).unwrap();
    assert_eq!(known(temp.path()).read_at_ns, now - 1_000_000);
}

#[test]
fn an_empty_table_read_replaces_only_an_aged_out_snapshot_with_events() {
    let temp = tempfile::tempdir().unwrap();
    let now = now_ns();
    let empty = afk::fold(vec![], now);
    let on = away_then_back(100, None, None);
    cort::afk_snapshot::write(temp.path(), &on, now - 1_000_000).unwrap();
    cort::afk_snapshot::write(temp.path(), &empty, now).unwrap();
    assert!(known(temp.path()).afk);
    // A replaced database: once the old file has aged out it no longer blocks.
    let temp = tempfile::tempdir().unwrap();
    let aged = now - cort::afk_snapshot::STALE_AFTER_NS - 1_000_000_000;
    cort::afk_snapshot::write(temp.path(), &on, aged).unwrap();
    cort::afk_snapshot::write(temp.path(), &empty, now).unwrap();
    assert!(!known(temp.path()).afk);
}

/// Take the snapshot lock the way a test holder needs it. One non-blocking attempt can find the
/// lock busy with no writer left: a process another test is spawning holds a copy of the closed
/// descriptor until its `exec`, and `flock` belongs to the open file, not to the descriptor.
fn hold_lock(path: &std::path::Path) -> fs::File {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match cort::upgrade::try_exclusive_lock(path) {
            Ok(held) => return held,
            Err(error) => assert!(
                std::time::Instant::now() < deadline,
                "the snapshot lock stayed busy: {error:?}"
            ),
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_writer_blocked_by_the_lock_gives_up_without_touching_the_file() {
    // Fix2 §1: compare-then-rename is one critical section under an exclusive flock beside
    // the snapshot. While someone else holds it, `write` retries without blocking for at
    // most 200 ms in total, then gives up unwritten — the next writer repairs it.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let now = now_ns();
    let base = away_then_back(100, None, None);
    cort::afk_snapshot::write(dir, &base, now - 1_000_000).unwrap();
    let before = cort::afk_snapshot::load(dir).unwrap();
    let lock_path = dir.join(".afk-snapshot.lock");
    let _held = hold_lock(&lock_path);
    let newer = away_then_back(100, Some(200), None);
    let started = std::time::Instant::now();
    cort::afk_snapshot::write(dir, &newer, now).unwrap();
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(1),
        "write waited past its lock budget: {took:?}"
    );
    assert_eq!(
        cort::afk_snapshot::load(dir),
        Some(before),
        "a refused writer touched the file"
    );
    drop(_held);
    // The lock released, the next writer lands.
    cort::afk_snapshot::write(dir, &newer, now).unwrap();
    assert!(!known(dir).afk);
}

#[test]
fn two_writers_interleaved_through_the_lock_newer_event_wins() {
    // An older writer held at the lock while a newer state is written cannot land after it:
    // both writers load only inside the lock, so the compare sees the winner's file.
    // A writer may give up after its 200 ms budget by design, so a round that took that long
    // (a loaded runner) proves nothing either way and is run again.
    for _ in 0..50 {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let now = now_ns();
        cort::afk_snapshot::write(&dir, &away_then_back(10, None, None), now - 5_000_000).unwrap();
        let held = hold_lock(&dir.join(".afk-snapshot.lock"));
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                cort::afk_snapshot::write(&dir, &away_then_back(20, None, None), now_ns())
            });
            let new = scope.spawn(|| {
                cort::afk_snapshot::write(&dir, &away_then_back(20, Some(30), None), now_ns())
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
            old.join().unwrap().unwrap();
            new.join().unwrap().unwrap();
        });
        if started.elapsed() >= std::time::Duration::from_millis(200) {
            continue;
        }
        let landed = known(&dir);
        assert_eq!(landed.state_at_ns, Some(30), "{landed:?}");
        assert!(!landed.afk, "{landed:?}");
        return;
    }
    panic!("no round finished inside the writers' 200 ms budget");
}

/// Hold the seam database exclusively while `run` starts, release after two seconds, and hand
/// back the instant of release: a clock taken before the blocked read is older than it.
fn while_locked(db: &std::path::Path, run: impl FnOnce() + Send) -> i128 {
    let lock = rusqlite::Connection::open(db).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    std::thread::scope(|scope| {
        let child = scope.spawn(run);
        std::thread::sleep(std::time::Duration::from_secs(2));
        let released = now_ns();
        lock.execute_batch("COMMIT").unwrap();
        child.join().unwrap();
        released
    })
}

#[test]
fn afk_status_stamps_the_snapshot_with_the_clock_before_its_read() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    fs::remove_file(bin.data.join("afk-snapshot.json")).unwrap();
    let released = while_locked(&bin.db_path, || {
        bin.ok_json(&["afk", "status"]);
    });
    assert!(known(&bin.data).read_at_ns < released);
}

#[test]
fn renew_background_stamps_the_snapshot_with_the_clock_before_its_read() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    fs::remove_file(bin.data.join("afk-snapshot.json")).unwrap();
    let released = while_locked(&bin.db_path, || {
        bin.run(&["role", "renew", "--background"], true);
    });
    assert!(known(&bin.data).read_at_ns < released);
}

// ---- a3: `cort afk maybe-back` ----

const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn away_id_of(bin: &Bin) -> String {
    bin.db_rows(
        "SELECT id FROM supervisor_presence WHERE kind = 'away' ORDER BY rowid DESC LIMIT 1",
    )[0][0]
        .clone()
}

#[test]
fn cli_maybe_back_records_once_per_away_and_never_a_back() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    let away_id = away_id_of(&bin);
    fs::remove_file(bin.data.join("afk-snapshot.json")).unwrap();
    let args = [
        "afk",
        "maybe-back",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_id,
    ];
    let first = bin.ok_json(&args);
    assert!(
        first["afk"] == json!(true) && first["maybe_back_at"].is_string(),
        "{first}"
    );
    assert!(known(&bin.data).maybe_back_at.is_some());
    bin.ok_json(&args);
    assert_eq!(
        bin.db_rows(
            "SELECT kind, session, prompt_sha256 FROM supervisor_presence WHERE kind != 'away'"
        ),
        vec![vec![
            "maybe_back".to_string(),
            "s1".to_string(),
            SHA.to_string()
        ]]
    );
    assert_eq!(
        bin.rows().last().unwrap(),
        &json!({"v":1,"verb":"maybe-back","quoted":false,"until_set":false,"outcome":"ok"})
    );
}

#[test]
fn cli_maybe_back_refuses_a_bad_hash_or_session_and_writes_nothing() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    let short = &SHA[1..];
    let not_hex = format!("g{short}");
    let long = format!("{SHA}0");
    for bad in [short, not_hex.as_str(), long.as_str(), ""] {
        let error = bin.err_json(
            &[
                "afk",
                "maybe-back",
                "--session",
                "s1",
                "--prompt-sha256",
                bad,
                "--away-id",
                "away000000000001",
            ],
            true,
        );
        assert_eq!(error["error"], json!("afk_prompt_sha256"), "{bad}: {error}");
    }
    let error = bin.err_json(
        &[
            "afk",
            "maybe-back",
            "--session",
            "  ",
            "--prompt-sha256",
            SHA,
            "--away-id",
            "away000000000001",
        ],
        true,
    );
    assert_eq!(error["error"], json!("afk_session"), "{error}");
    // A bad away id is refused the same way, before anything is written.
    let too_long = "a".repeat(65);
    for bad in ["", "with space", "slash/id", too_long.as_str()] {
        let error = bin.err_json(
            &[
                "afk",
                "maybe-back",
                "--session",
                "s1",
                "--prompt-sha256",
                SHA,
                "--away-id",
                bad,
            ],
            true,
        );
        assert_eq!(error["error"], json!("afk_away_id"), "{bad}: {error}");
    }
    assert!(bin
        .db_rows("SELECT id FROM supervisor_presence WHERE kind = 'maybe_back'")
        .is_empty());
    // A missing flag (here --away-id, there --prompt-sha256) is an ordinary argument error.
    bin.err_json(
        &[
            "afk",
            "maybe-back",
            "--session",
            "s1",
            "--prompt-sha256",
            SHA,
        ],
        true,
    );
    bin.err_json(&["afk", "maybe-back", "--session", "s1"], true);
}

#[test]
fn cli_maybe_back_from_a_previous_period_is_period_over_and_writes_nothing() {
    // Fix2 §4 at the CLI: period A's delayed child, run after `off` and period B's `on`,
    // exits 0, says `period_over` in its output and usage row, and leaves B's slot free.
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away a"]);
    let away_a = away_id_of(&bin);
    bin.ok_json(&["afk", "off", "--quote", "back"]);
    bin.ok_json(&["afk", "on", "--quote", "away b"]);
    let away_b = away_id_of(&bin);
    assert_ne!(away_a, away_b);

    let stale = bin.ok_json(&[
        "afk",
        "maybe-back",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_a,
    ]);
    assert_eq!(stale["outcome"], json!("period_over"), "{stale}");
    assert_eq!(stale["afk"], json!(true), "{stale}");
    assert_eq!(stale["maybe_back_at"], Value::Null, "{stale}");
    assert!(bin
        .db_rows("SELECT id FROM supervisor_presence WHERE kind = 'maybe_back'")
        .is_empty());
    assert_eq!(
        bin.rows().last().unwrap(),
        &json!({"v":1,"verb":"maybe-back","quoted":false,"until_set":false,"outcome":"period_over"})
    );

    // B's own child still records.
    let fresh = bin.ok_json(&[
        "afk",
        "maybe-back",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_b,
    ]);
    assert!(fresh.get("outcome").is_none(), "{fresh}");
    assert!(fresh["maybe_back_at"].is_string(), "{fresh}");
    assert_eq!(
        bin.db_rows("SELECT kind FROM supervisor_presence WHERE kind = 'maybe_back'"),
        vec![vec!["maybe_back".to_string()]]
    );
}

// ---- a3/#27: `cort afk back-dot` ----

#[test]
fn cli_back_dot_records_guarded_back_once_even_after_maybe_back() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    let away_id = away_id_of(&bin);
    // The weak signal landed first, as in the issue's reproduction.
    bin.ok_json(&[
        "afk",
        "maybe-back",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_id,
    ]);
    let args = [
        "afk",
        "back-dot",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_id,
    ];
    let first = bin.ok_json(&args);
    assert_eq!(first["afk"], json!(false), "{first}");
    assert_eq!(first["wrote"], json!(true), "{first}");
    assert!(first.get("outcome").is_none(), "{first}");
    assert!(
        !known(&bin.data).afk,
        "the snapshot the verb refreshed reads present"
    );
    assert_eq!(
        bin.db_rows(
            "SELECT quote, session, prompt_sha256 FROM supervisor_presence WHERE kind = 'back'"
        ),
        vec![vec![".".to_string(), "s1".to_string(), SHA.to_string()]]
    );
    assert_eq!(
        bin.rows().last().unwrap(),
        &json!({"v":1,"verb":"back-dot","quoted":false,"until_set":false,"outcome":"ok"})
    );
    // A second machine's duplicate `.` for the same period writes nothing more.
    let again = bin.ok_json(&args);
    assert_eq!(again["outcome"], json!("period_over"), "{again}");
    assert_eq!(again["wrote"], json!(false), "{again}");
    assert_eq!(again["afk"], json!(false), "{again}");
    assert_eq!(
        bin.db_rows("SELECT id FROM supervisor_presence WHERE kind = 'back'"),
        vec![vec![afk::back_dot_id(&away_id)]]
    );

    // Lean agrees: present, and a period_over prefix for the already-back period.
    bin.ok_json(&["afk", "on", "--quote", "away again"]);
    let away2 = away_id_of(&bin);
    let out = bin.run(
        &[
            "afk",
            "back-dot",
            "--session",
            "s1",
            "--prompt-sha256",
            SHA,
            "--away-id",
            &away2,
            "-f",
            "lean",
        ],
        true,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "supervisor: present (nobody recorded AFK)\n"
    );
}

#[test]
fn cli_back_dot_from_a_previous_period_is_period_over_and_writes_nothing() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away a"]);
    let away_a = away_id_of(&bin);
    bin.ok_json(&["afk", "off", "--quote", "back"]);
    bin.ok_json(&["afk", "on", "--quote", "away b"]);
    let away_b = away_id_of(&bin);
    assert_ne!(away_a, away_b);

    let stale = bin.ok_json(&[
        "afk",
        "back-dot",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_a,
    ]);
    assert_eq!(stale["outcome"], json!("period_over"), "{stale}");
    assert_eq!(stale["wrote"], json!(false), "{stale}");
    assert_eq!(stale["afk"], json!(true), "{stale}");
    assert_eq!(
        bin.db_rows(&format!(
            "SELECT id FROM supervisor_presence WHERE id = '{}'",
            afk::back_dot_id(&away_a)
        )),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        bin.rows().last().unwrap(),
        &json!({"v":1,"verb":"back-dot","quoted":false,"until_set":false,"outcome":"period_over"})
    );

    let fresh = bin.ok_json(&[
        "afk",
        "back-dot",
        "--session",
        "s1",
        "--prompt-sha256",
        SHA,
        "--away-id",
        &away_b,
    ]);
    assert_eq!(fresh["afk"], json!(false), "{fresh}");
    assert_eq!(fresh["wrote"], json!(true), "{fresh}");
}

#[test]
fn cli_back_dot_refuses_a_bad_hash_session_or_away_id_and_writes_nothing() {
    let bin = Bin::new(true);
    bin.ok_json(&["afk", "on", "--quote", "away"]);
    let error = bin.err_json(
        &[
            "afk",
            "back-dot",
            "--session",
            "s1",
            "--prompt-sha256",
            "not-hex",
            "--away-id",
            "away000000000001",
        ],
        true,
    );
    assert_eq!(error["error"], json!("afk_prompt_sha256"), "{error}");
    let error = bin.err_json(
        &[
            "afk",
            "back-dot",
            "--session",
            "  ",
            "--prompt-sha256",
            SHA,
            "--away-id",
            "away000000000001",
        ],
        true,
    );
    assert_eq!(error["error"], json!("afk_session"), "{error}");
    let error = bin.err_json(
        &[
            "afk",
            "back-dot",
            "--session",
            "s1",
            "--prompt-sha256",
            SHA,
            "--away-id",
            "with space",
        ],
        true,
    );
    assert_eq!(error["error"], json!("afk_away_id"), "{error}");
    assert!(bin
        .db_rows("SELECT id FROM supervisor_presence WHERE kind = 'back'")
        .is_empty());
}
