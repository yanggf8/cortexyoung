//! Store tests for what is left of `cort role` (`cort::role_store`): `who` and `show` over the
//! rows older versions wrote into `project_roles`. Nothing writes that table any more, so every
//! event here is inserted straight into the in-memory Hrana server the other store tests use.

use cort::memory_store::{self, alias_add_with, alias_remove_with, AliasFrom, Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use cort::role_store;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Counted {
    inner: Arc<SqliteTransport>,
    posts: Arc<AtomicUsize>,
}

impl Transport for Counted {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.posts.fetch_add(1, Ordering::SeqCst);
        self.inner.post(url, body, headers)
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
    posts: Arc<AtomicUsize>,
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init"],
            vec!["remote", "add", "origin", "https://example.test/roles.git"],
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
        let posts = Arc::new(AtomicUsize::new(0));
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Counted {
                inner: inner.clone(),
                posts: posts.clone(),
            }),
        )
        .unwrap();
        let fixture = Self {
            temp,
            ledger,
            inner,
            posts,
        };
        // A read against a brand-new database provisions every table.
        fixture.who();
        fixture
    }

    fn root(&self) -> &Path {
        self.temp.path()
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

    fn insert_under(&self, project: &str, event: Value) {
        self.query(&format!(
            "INSERT INTO project_roles VALUES ('{project}', '{}', '{event}')",
            event["id"].as_str().unwrap(),
        ));
    }

    fn insert(&self, event: Value) {
        self.insert_under(&memory_store::project(self.root()).unwrap(), event);
    }

    fn who(&self) -> Value {
        role_store::who_with(self.root(), &self.ledger).unwrap()
    }

    fn show(&self, role: Option<&str>) -> Value {
        role_store::show_with(self.root(), role, &self.ledger).unwrap()
    }

    fn listed(&self) -> Vec<String> {
        self.show(None)["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["role"].as_str().unwrap().to_string())
            .collect()
    }
}

/// An event of `kind` for `role`, `minutes` old, with `extra` keys merged in.
fn event(id: u64, kind: &str, role: &str, minutes: i128, extra: Value) -> Value {
    let mut event = json!({
        "id": format!("{id:016x}"), "kind": kind, "role": role,
        "recorded_at": (now_ns() - minutes * 60_000_000_000).to_string(),
    });
    for (key, value) in extra.as_object().unwrap() {
        event[key] = value.clone();
    }
    event
}

#[test]
fn a_role_read_provisions_every_table_and_answers_empty() {
    let f = Fixture::new();
    let tables = f
        .query("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'project_%'")
        .len();
    assert_eq!(tables, 9);
    assert_eq!(f.who()["holders"], json!([]));
    assert_eq!(f.show(None)["roles"], json!([]));
}

#[test]
fn a_card_its_placements_and_its_lease_are_shown() {
    let f = Fixture::new();
    f.insert(event(
        1,
        "define",
        "dev",
        9,
        json!({"duties": "build", "model": "claude-opus", "as": "agent-proposal"}),
    ));
    f.insert(event(
        2,
        "assign",
        "dev",
        8,
        json!({"host": "nuc", "as": "human"}),
    ));
    f.insert(event(
        3,
        "claim",
        "dev",
        1,
        json!({"session": "session-a", "host": "nuc", "model": "glm-5.3"}),
    ));
    let one = f.show(Some("dev"));
    assert_eq!(one["role"]["duties"], "build", "{one}");
    assert_eq!(one["role"]["as"], "agent-proposal", "{one}");
    assert_eq!(one["role"]["assigned_hosts"], json!(["nuc"]), "{one}");
    assert_eq!(one["role"]["lease"]["state"], "live", "{one}");
    assert_eq!(one["role"]["lease"]["drift"], json!(["model"]), "{one}");
    assert_eq!(one["placements"], json!([{"role": "dev", "host": "nuc"}]));
    let lean = role_store::render_lean("show", &one);
    assert!(lean.starts_with("role\tdev (agent proposal)\n"), "{lean}");
    assert!(lean.contains("assigned\tnuc\n"), "{lean}");
    let list = role_store::render_lean("show", &f.show(None));
    assert_eq!(list, "dev (agent proposal)\tnuc\tsession-\tlive\n");
}

#[test]
fn an_agent_proposal_host_is_marked_in_both_lean_forms() {
    let f = Fixture::new();
    let own = json!({"session": "s1", "host": "nuc", "as": "agent-proposal"});
    f.insert(event(1, "claim", "dev", 5, own.clone()));
    f.insert(event(2, "assign", "dev", 4, own));
    let one = f.show(Some("dev"));
    assert_eq!(one["role"]["assigned_hosts"], json!(["nuc"]), "{one}");
    assert_eq!(
        one["placements"],
        json!([{"role": "dev", "host": "nuc", "as": "agent-proposal"}]),
        "{one}"
    );
    let lean = role_store::render_lean("show", &one);
    assert!(lean.contains("assigned\tnuc (agent proposal)\n"), "{lean}");
}

#[test]
fn a_released_lease_holds_nobody_and_lists_only_a_defined_role() {
    let f = Fixture::new();
    let held = |s: &str| json!({"session": s, "host": "nuc"});
    f.insert(event(1, "define", "dev", 90, json!({"duties": "build"})));
    f.insert(event(2, "claim", "dev", 5, held("session-a")));
    f.insert(event(3, "claim", "ops", 60, held("session-b")));
    assert_eq!(f.listed(), ["dev", "ops"]);
    let who = f.who();
    assert_eq!(who["holders"][0]["state"], "live", "{who}");
    assert_eq!(who["holders"][1]["state"], "stale", "{who}");
    f.insert(event(4, "release", "dev", 4, held("session-a")));
    f.insert(event(5, "release", "ops", 4, held("session-b")));
    // `dev` keeps its card; `ops` had neither a card nor a placement.
    assert_eq!(f.listed(), ["dev"]);
    assert!(f.show(Some("dev"))["role"].get("lease").is_none());
    assert_eq!(f.show(Some("ops"))["role"]["defined"], false);
    assert_eq!(f.who()["holders"], json!([]));
}

#[test]
fn an_invalid_role_name_is_refused_before_any_network_round_trip() {
    let f = Fixture::new();
    let before = f.posts.load(Ordering::SeqCst);
    let error = role_store::show_with(f.root(), Some("Bad_Name"), &f.ledger).unwrap_err();
    assert!(matches!(&error, LedgerError::Message(m) if m.starts_with("role_name_invalid")));
    assert_eq!(f.posts.load(Ordering::SeqCst), before);
}

#[test]
fn old_role_rows_are_read_across_an_alias_and_still_keep_it_from_splitting_them() {
    // Rows under the old id alone: linked, read, unlinked.
    let f = Fixture::new();
    f.insert_under(
        OLD,
        event(1, "define", "dev", 9, json!({"duties": "build"})),
    );
    let old = || AliasFrom::Project(OLD.into());
    let added = alias_add_with(f.root(), old(), &f.ledger).unwrap();
    assert_eq!(added.outcome, "linked");
    assert_eq!(f.show(Some("dev"))["role"]["duties"], "build");
    alias_remove_with(f.root(), old(), &f.ledger).unwrap();
    assert_eq!(f.listed(), Vec::<String>::new());

    let held = |s: &str| json!({"session": s, "host": "nuc"});
    for (current, named) in [
        // One role on both sides.
        (event(2, "claim", "dev", 1, held("session-a")), "role dev"),
        // One session across two roles.
        (
            event(2, "claim", "ops", 1, held("session-s")),
            "role session session-s",
        ),
    ] {
        let f = Fixture::new();
        f.insert_under(OLD, event(1, "claim", "dev", 60, held("session-s")));
        f.insert(current);
        alias_add_with(f.root(), old(), &f.ledger).unwrap();
        let error = match alias_remove_with(f.root(), old(), &f.ledger).unwrap_err() {
            LedgerError::Message(message) => message,
            other => panic!("{other:?}"),
        };
        assert!(error.starts_with("alias_in_use"), "{error}");
        assert!(error.contains(named), "{error}");
    }
}

#[test]
fn who_json_is_the_pinned_machine_contract_for_none_live_and_stale() {
    // #23: `cort role who -f json` prints this payload verbatim, so its shape is the stable
    // contract a program consumer parses instead of the lean TSV.
    const MIN_NS: i128 = 60_000_000_000;
    let f = Fixture::new();

    // No holder anywhere: the pinned top level, an empty holders array.
    let who = f.who();
    let top: Vec<&String> = who.as_object().unwrap().keys().collect();
    assert_eq!(top, ["holders", "project_id"], "{who}");
    assert_eq!(who["holders"], json!([]), "{who}");

    // Live: every field the row carries, null where it carries none (this claim, no harness).
    f.insert(json!({
        "id": "57b1000000000000", "kind": "claim", "role": "dev",
        "session": "session-a", "host": "red", "model": "glm-5.3", "account": "test-account",
        "recorded_at": (now_ns() - MIN_NS).to_string(),
    }));
    let stale_at = now_ns() - 45 * MIN_NS;
    f.insert(json!({
        "id": "57b1000000000001", "kind": "claim", "role": "ops",
        "session": "gone-session", "host": "old-host", "harness": "codex",
        "recorded_at": stale_at.to_string(),
    }));
    let who = f.who();
    let holders = who["holders"].as_array().unwrap();
    // Sorted by role name (the cast map's order), never database order.
    assert_eq!(
        holders
            .iter()
            .map(|h| h["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["dev", "ops"],
        "{who}"
    );
    let dev = &holders[0];
    let dev_keys: Vec<&String> = dev.as_object().unwrap().keys().collect();
    assert_eq!(
        dev_keys,
        [
            "account",
            "claimed_at",
            "ended_with_sleep",
            "expires_at",
            "harness",
            "host",
            "last_seen",
            "model",
            "role",
            "session",
            "state",
        ],
        "{dev}"
    );
    assert_eq!(dev["session"], "session-a");
    assert_eq!(dev["host"], "red");
    assert_eq!(dev["model"], "glm-5.3");
    assert!(dev["harness"].is_null(), "{dev}");
    assert_eq!(dev["state"], "live");
    assert_eq!(dev["ended_with_sleep"], false);
    let dev_last_seen: i128 = dev["last_seen"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        dev["expires_at"].as_str().unwrap().parse::<i128>().unwrap(),
        dev_last_seen + 30 * MIN_NS,
        "{dev}"
    );
    assert!(dev.get("drift").is_none(), "no drift, no drift key: {dev}");

    // Stale (expired, not taken over): the holder still stands, state says stale, the
    // expiry instant is in the past, and fields the claim never carried are null.
    let ops = &holders[1];
    assert_eq!(ops["session"], "gone-session");
    assert_eq!(ops["state"], "stale", "{ops}");
    assert_eq!(ops["harness"], "codex");
    assert!(ops["model"].is_null(), "{ops}");
    assert!(ops["account"].is_null(), "{ops}");
    assert_eq!(ops["claimed_at"], stale_at.to_string());
    assert_eq!(
        ops["expires_at"].as_str().unwrap().parse::<i128>().unwrap(),
        stale_at + 30 * MIN_NS,
        "{ops}"
    );

    // Released: the role leaves `holders` entirely, so "no holder" and "released" read the
    // same here by design — who lists standing leases only.
    f.insert(json!({
        "id": "57b1000000000002", "kind": "release", "role": "ops",
        "session": "gone-session", "why": "sleep",
        "recorded_at": (stale_at + MIN_NS).to_string(),
    }));
    let who = f.who();
    let roles: Vec<&str> = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["dev"], "{who}");

    // The lean rendering of the same payload is unchanged: eight TSV fields, none empty.
    let lean = role_store::render_lean("who", &who);
    assert_eq!(lean.lines().count(), 1, "{lean}");
    assert_eq!(lean.split('\t').count(), 8, "{lean:?}");
}
