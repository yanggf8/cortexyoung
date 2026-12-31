//! `cort memory recall` under the lifecycle fold, against the fake transport only.

use cort::memory_lifecycle::{fold, State};
use cort::memory_store::{self, Ledger, LedgerError};
use cort::remote::{SqliteTransport, Transport};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const NS: i128 = 1_000_000_000;
const DAY: i128 = 86_400 * NS;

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

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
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
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Shared(inner.clone())),
        )
        .unwrap();
        let f = Self {
            _temp: temp,
            ledger,
            inner,
        };
        // A read provisions the tables, exactly as `recall` does.
        f.ledger.read(&f.project()).unwrap();
        f
    }
    fn root(&self) -> &Path {
        self._temp.path()
    }
    fn project(&self) -> String {
        memory_store::project(self.root()).unwrap()
    }
    fn sql(&self, sql: &str) {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
    }
    fn entry(&self, id: &str, key: &str, claim: &str, at_ns: i128) {
        let entry = json!({"id":id,"key":key,"claim":claim,"source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,"recorded_at":at_ns.to_string()});
        self.sql(&format!(
            "INSERT INTO project_memory VALUES ('{}', '{id}', '{}')",
            self.project(),
            entry.to_string().replace('\'', "''")
        ));
    }
    fn lifecycle(&self, id: &str, kind: &str, entry: Option<&str>, at_ns: i128) {
        let event = json!({"id":id,"kind":kind,"entry":entry,"recorded_at":at_ns.to_string()});
        self.lifecycle_body(id, &event.to_string());
    }
    fn lifecycle_body(&self, id: &str, body: &str) {
        self.sql(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{}', '{id}', '{}')",
            self.project(),
            body.replace('\'', "''")
        ));
    }
    fn entry_in(&self, project: &str, id: &str, key: &str, claim: &str, at_ns: i128) {
        let entry = json!({"id":id,"key":key,"claim":claim,"source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,"recorded_at":at_ns.to_string()});
        self.sql(&format!(
            "INSERT INTO project_memory VALUES ('{project}', '{id}', '{}')",
            entry.to_string().replace('\'', "''")
        ));
    }
    fn life_in(&self, project: &str, id: &str, kind: &str, entry: Option<&str>, at_ns: i128) {
        let event = json!({"id":id,"kind":kind,"entry":entry,"recorded_at":at_ns.to_string()});
        self.sql(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{project}', '{id}', '{}')",
            event.to_string().replace('\'', "''")
        ));
    }
    fn recall(&self, query: &str, include_hidden: bool) -> Value {
        serde_json::to_value(
            memory_store::recall_all_with(self.root(), query, &self.ledger, include_hidden)
                .unwrap(),
        )
        .unwrap()
    }
}

fn ids(recall: &Value) -> Vec<String> {
    recall["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn recall_hides_archived_on_enabled_project() {
    let f = Fixture::new();
    let now = now_ns();
    f.entry("live0001", "k-live", "alpha live", now - DAY);
    f.entry("shelf001", "k-shelf", "alpha shelved", now - DAY);
    f.lifecycle("on000001", "on", None, now - 2 * DAY);
    f.lifecycle("arc00001", "archive", Some("shelf001"), now - DAY / 2);

    let shown = f.recall("alpha", false);
    assert_eq!(ids(&shown), ["live0001"]);
    assert!(shown["hits"][0].get("lifecycle").is_none());
    assert!(shown.get("lifecycle_unreadable").is_none());
    // `recall_with` is the same as include_hidden = false.
    let with =
        serde_json::to_value(memory_store::recall_with(f.root(), "alpha", &f.ledger).unwrap())
            .unwrap();
    assert_eq!(with, shown);

    let all = f.recall("alpha", true);
    assert_eq!(ids(&all), ["live0001", "shelf001"]);
    assert_eq!(all["hits"][1]["lifecycle"], "archived");
    assert!(all["hits"][0].get("lifecycle").is_none());
}

#[test]
fn wrong_entry_absent_from_recall_partial_fallback_keys_and_all() {
    let f = Fixture::new();
    let now = now_ns();
    // The wrong entry is the query's only full-term match; the live entry shares two of
    // its three terms, so a correct answer falls through to the visible partial.
    f.entry(
        "wrong001",
        "zephyr-key",
        "quixotic zephyr lantern",
        now - DAY,
    );
    f.entry(
        "live0001",
        "zephyr-live",
        "quixotic lantern shiny",
        now - DAY,
    );
    f.lifecycle("on000001", "on", None, now - 2 * DAY);
    f.lifecycle("wrong001e", "wrong", Some("wrong001"), now - DAY / 2);

    let shown = f.recall("quixotic zephyr lantern", false);
    assert_eq!(ids(&shown), ["live0001"], "{shown}");

    let all = f.recall("quixotic zephyr lantern", true);
    let mut all_ids = ids(&all);
    all_ids.sort();
    assert_eq!(all_ids, ["live0001", "wrong001"]);
    let wrong_hit = all["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "wrong001")
        .unwrap();
    assert_eq!(wrong_hit["lifecycle"], "wrong");

    // Layer 1 (--keys): absent without --all, present labelled with --all.
    let key_ids = |include_hidden: bool| {
        let report = memory_store::recall_keys_with(
            f.root(),
            &["zephyr".to_string()],
            &f.ledger,
            include_hidden,
        )
        .unwrap();
        let hits: Vec<String> = report["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_str().unwrap().to_string())
            .collect();
        (report, hits)
    };
    let (plain, plain_ids) = key_ids(false);
    assert_eq!(plain_ids, ["live0001"], "{plain}");
    let (with_all, all_key_ids) = key_ids(true);
    let mut sorted = plain_ids.clone();
    sorted.append(&mut all_key_ids.clone());
    sorted.sort();
    assert_eq!(sorted, ["live0001", "live0001", "wrong001"]);
    let wrong_row = with_all["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "wrong001")
        .unwrap();
    assert_eq!(wrong_row["state"], "wrong");
    assert!(with_all["next"]
        .as_str()
        .is_some_and(|n| n.contains("recall")));
}

#[test]
fn disabled_project_ignores_archive_rows() {
    let f = Fixture::new();
    let now = now_ns();
    f.entry("shelf001", "k-shelf", "alpha shelved", 5);
    f.lifecycle("arc00001", "archive", Some("shelf001"), now - DAY / 2);
    assert_eq!(f.recall("alpha", false), golden_hit("shelf001", "k-shelf"));
}

/// The recall JSON of one unsourced entry recorded at 5 ns, as the pre-lifecycle path printed it.
fn golden_hit(id: &str, key: &str) -> Value {
    json!({
        "ledger_status": "present",
        "hits": [{
            "id": id, "key": key, "claim": "alpha shelved", "unsourced": true,
            "recorded_at": "5", "recorded_at_utc": "1970-01-01T00:00:00Z",
            "evidence_status": "unsourced"
        }]
    })
}

#[test]
fn disabled_project_without_rows_is_the_pre_lifecycle_answer() {
    let f = Fixture::new();
    f.entry("shelf001", "k-shelf", "alpha shelved", 5);
    for include_hidden in [false, true] {
        assert_eq!(
            f.recall("alpha", include_hidden),
            golden_hit("shelf001", "k-shelf")
        );
    }
}

#[test]
fn disabled_project_still_reports_a_bad_row() {
    let f = Fixture::new();
    f.entry("shelf001", "k-shelf", "alpha shelved", 5);
    f.lifecycle_body("bad00001", "{not json");
    let shown = f.recall("alpha", false);
    assert_eq!(shown["lifecycle_unreadable"], 1);
    assert!(shown["lifecycle_hint"]
        .as_str()
        .unwrap()
        .contains("cort memory list"));
    // Apart from the two disclosure fields the answer is the pre-lifecycle one.
    let mut rest = shown.clone();
    rest.as_object_mut().unwrap().remove("lifecycle_unreadable");
    rest.as_object_mut().unwrap().remove("lifecycle_hint");
    assert_eq!(rest, golden_hit("shelf001", "k-shelf"));
}

#[test]
fn recall_reports_unreadable_rows() {
    let f = Fixture::new();
    let now = now_ns();
    f.entry("live0001", "k-live", "alpha live", now - DAY);
    f.lifecycle("on000001", "on", None, now - 2 * DAY);
    f.lifecycle_body("bad00001", "{not json");
    f.lifecycle_body(
        "bad00002",
        &json!({"id":"bad00002","kind":"archive","recorded_at":"5"}).to_string(),
    );
    let recall = f.recall("alpha", false);
    assert_eq!(ids(&recall), ["live0001"]);
    assert_eq!(recall["lifecycle_unreadable"], 2);
    let hint = recall["lifecycle_hint"].as_str().unwrap();
    assert!(hint.contains("cort memory list") && hint.contains("cort memory recall --all"));
}

#[test]
fn record_replace_on_archived_key_is_shown_again() {
    let f = Fixture::new();
    let first = memory_store::record_with(
        f.root(),
        "choice",
        "old",
        Path::new("decision.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap();
    let now = now_ns();
    f.lifecycle("on000001", "on", None, now - 2 * DAY);
    f.lifecycle("arc00001", "archive", Some(&first.id), now);
    assert!(f.recall("choice", false)["hits"]
        .as_array()
        .unwrap()
        .is_empty());

    // The archived entry keeps the key: a plain record is refused, `--replace` works.
    let plain = memory_store::record_options_with(
        f.root(),
        "choice",
        "new",
        Path::new("decision.md"),
        1,
        &[],
        false,
        &f.ledger,
    );
    assert!(
        // The key is still taken (this is the refusal `main.rs` shows, not the race-lost
        // `ChainTaken`): it names the archived entry and asks for --supersedes or --replace.
        matches!(&plain, Err(LedgerError::Message(m))
            if m.contains("an active entry has this key") && m.contains(&first.id)
                && m.contains("--replace")),
        "{plain:?}"
    );
    let replacement = memory_store::record_options_with(
        f.root(),
        "choice",
        "new",
        Path::new("decision.md"),
        1,
        &[],
        true,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(replacement.supersedes.as_deref(), Some(first.id.as_str()));

    let shown = f.recall("choice", false);
    assert_eq!(ids(&shown), std::slice::from_ref(&replacement.id));
    assert!(shown["hits"][0].get("lifecycle").is_none());

    let (ledger, rows) = f.ledger.read_with_lifecycle(&f.project()).unwrap();
    let view = fold(&ledger, rows.events, rows.unreadable);
    assert_eq!(view.state_of(&replacement.id), Some(State::Active));
}

/// The global merge (#20) is capped at 5 hits and reports the rest: seven global matches,
/// five shown, two omitted.
#[test]
fn recall_caps_global_hits_at_five() {
    let f = Fixture::new();
    let now = now_ns();
    let at = now - DAY;
    let global = memory_store::global_project().to_string();
    f.lifecycle("on000001", "on", None, now - 2 * DAY);
    f.life_in(&global, "gon00001", "on", None, now - 2 * DAY);
    for i in 1..=7 {
        f.entry_in(
            &global,
            &format!("glob{i:04}"),
            &format!("g-key-{i}"),
            "alpha global lesson",
            at,
        );
    }
    f.entry("proj0001", "k-proj", "alpha project note", at);

    let recall = f.recall("alpha", false);
    let globals = ids(&recall)
        .iter()
        .filter(|id| id.starts_with("glob"))
        .count();
    assert_eq!(globals, 5, "{recall}");
    assert_eq!(recall["global_omitted"], 2, "{recall}");
}

/// #52 through the public recall seam: a 70-day entry whose one use is 65 days old is `rare`,
/// sorted below the recent hit and labelled; an 8-day entry is still `short_term`, unlabelled.
#[test]
fn explicit_recall_sorts_and_labels_a_rare_hit() {
    let f = Fixture::new();
    let now = now_ns();
    f.lifecycle("on1", "on", None, now - 80 * DAY);
    f.entry(
        "rare0001",
        "aaa-rare",
        "storematch words here",
        now - 70 * DAY,
    );
    f.entry(
        "eight001",
        "zzz-eight",
        "storematch words here",
        now - 8 * DAY,
    );
    f.sql("CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind))");
    let day = cort::memory_tiers::utc_iso(now - 65 * DAY)[..10].to_string();
    f.sql(&format!(
        "INSERT INTO project_memory_use VALUES ('{}', 'rare0001', '{day}', 'use')",
        f.project()
    ));
    let recall = f.recall("storematch", false);
    assert_eq!(ids(&recall), ["eight001", "rare0001"], "{recall}");
    let hits = recall["hits"].as_array().unwrap();
    assert!(hits[0].get("lifecycle").is_none(), "{}", hits[0]);
    assert_eq!(hits[1]["lifecycle"], "rare", "{}", hits[1]);
    assert_eq!(hits[1]["claim"], "storematch words here");
    assert!(
        hits.iter().all(|hit| hit.get("stale").is_none()),
        "{recall}"
    );
}

/// #52: an entry stored under a former project id is staged like any other: its use rows and
/// its supersession links are read across the whole alias component.
#[test]
fn an_aliased_entry_is_staged_from_its_own_trail_and_links() {
    let f = Fixture::new();
    let now = now_ns();
    f.lifecycle("on1", "on", None, now - 80 * DAY);
    f.sql(&format!(
        "INSERT INTO project_aliases VALUES ('former', '{}', 'now', 'test')",
        f.project()
    ));
    f.entry_in(
        "former",
        "used0001",
        "aaa",
        "aliasmatch used",
        now - 50 * DAY,
    );
    f.entry_in(
        "former",
        "idle0001",
        "bbb",
        "aliasmatch idle",
        now - 50 * DAY,
    );
    f.sql("CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind))");
    for (ago, kind) in [(30, "use"), (20, "hit")] {
        let day = cort::memory_tiers::utc_iso(now - ago * DAY)[..10].to_string();
        f.sql(&format!(
            "INSERT INTO project_memory_use VALUES ('former', 'used0001', '{day}', '{kind}')"
        ));
    }
    let recall = f.recall("aliasmatch", false);
    assert_eq!(ids(&recall), ["used0001", "idle0001"], "{recall}");
    let hits = recall["hits"].as_array().unwrap();
    assert!(hits[0].get("lifecycle").is_none(), "{}", hits[0]);
    assert_eq!(hits[1]["lifecycle"], "rare", "{}", hits[1]);
}

const USE_TABLE: &str = "CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind))";

/// A bad use row of an archived entry, shown by `--all`, unstages nothing else.
#[test]
fn a_bad_use_row_of_a_hidden_entry_does_not_unstage_a_recall() {
    let f = Fixture::new();
    let now = now_ns();
    f.lifecycle("on1", "on", None, now - 80 * DAY);
    f.entry("rare0001", "aaa", "hiddenbad words", now - 70 * DAY);
    f.entry("shelf001", "bbb", "hiddenbad words", now - 70 * DAY);
    f.lifecycle("arc00001", "archive", Some("shelf001"), now - DAY);
    f.sql(USE_TABLE);
    f.sql(&format!(
        "INSERT INTO project_memory_use VALUES ('{}', 'shelf001', 'not-a-day', 'use')",
        f.project()
    ));
    let recall = f.recall("hiddenbad", true);
    let rare = recall["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "rare0001")
        .unwrap();
    assert_eq!(rare["lifecycle"], "rare", "{recall}");
}

fn rare_of(f: &Fixture, query: &str) -> Option<memory_store::RareHits> {
    memory_store::recall_report_counted_with(
        f.root(),
        &memory_store::RecallRequest {
            query,
            also: &[],
            keys: false,
            include_hidden: false,
        },
        &f.ledger,
    )
    .unwrap()
    .rare
}

#[test]
fn rare_counts_are_absent_when_the_global_search_failed_or_a_counted_part_is_unstaged() {
    let global = memory_store::global_project().to_string();
    let now = now_ns();
    // Control: both scopes staged.
    let f = Fixture::new();
    f.lifecycle("on000001", "on", None, now - 80 * DAY);
    f.life_in(&global, "gon00001", "on", None, now - 80 * DAY);
    f.entry("proj0001", "k-proj", "countword note", now - 70 * DAY);
    f.entry_in(
        &global,
        "glob0001",
        "k-glob",
        "countword lesson",
        now - 70 * DAY,
    );
    f.sql(USE_TABLE);
    assert_eq!(rare_of(&f, "countword").map(|r| r.rare), Some(2));

    // A matched global scope that is not switched on was not staged.
    f.life_in(&global, "goff0001", "off", None, now - DAY);
    assert_eq!(rare_of(&f, "countword"), None);

    // An unreadable global search.
    let f = Fixture::new();
    f.lifecycle("on000001", "on", None, now - 80 * DAY);
    f.entry("proj0001", "k-proj", "countword note", now - 70 * DAY);
    f.sql(USE_TABLE);
    assert_eq!(rare_of(&f, "countword").map(|r| r.rare), Some(1));
    f.sql(&format!(
        "INSERT INTO project_memory VALUES ('{global}', 'broken01', 'countword not json')"
    ));
    assert_eq!(rare_of(&f, "countword"), None);
}
