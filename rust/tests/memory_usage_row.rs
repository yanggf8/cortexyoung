//! The usage row `cort memory record` and `recall` write (#52), read back from `usage.db` after a
//! run of the binary against a file-backed database (the debug-only sqlite seam).

// The sqlite seam is compiled into debug builds only.
#![cfg(debug_assertions)]

use cort::remote::{SqliteTransport, Transport};
use serde_json::{json, Value};
use std::process::Command;

const DAY: u128 = 86_400 * 1_000_000_000;

struct Fixture {
    temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            temp: tempfile::tempdir().unwrap(),
        }
    }

    /// Runs `cort memory <args>` and returns the usage row it wrote.
    fn row(&self, args: &[&str]) -> Value {
        let root = self.temp.path();
        let out = Command::new(env!("CARGO_BIN_EXE_cort"))
            .arg("memory")
            .args(args)
            .current_dir(root)
            .env("CORT_MEMORY_DIR", root.join("data"))
            .env("CORT_CACHE_DIR", root.join("cache"))
            .env("CORT_MEMORY_PROJECT", "rowproj")
            .env("CORT_TEST_WAKE_SQLITE_DB", root.join("ledger.db"))
            .env("HOME", root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let conn = rusqlite::Connection::open(root.join("cache/usage.db")).unwrap();
        let summary: String = conn
            .query_row(
                "SELECT args_summary FROM command_log ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&summary).unwrap()
    }

    fn sql(&self, sql: &str) -> Value {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let answer = SqliteTransport::open(&self.temp.path().join("ledger.db"))
            .unwrap()
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
        value
    }
}

#[test]
fn record_and_recall_rows_carry_the_stage_fields() {
    let f = Fixture::new();
    let plain = f.row(&["record", "--key", "plain", "--claim", "rowword plain"]);
    assert!(plain.get("corrected").is_none(), "{plain}");
    let marked = f.row(&[
        "record",
        "--key",
        "fixed",
        "--claim",
        "othertopic",
        "--corrected",
        "no, it is the other one",
    ]);
    assert_eq!(marked["corrected"], true, "{marked}");

    // Lifecycle off: nothing is staged, so no count.
    let off = f.row(&["recall", "rowword"]);
    assert!(off.get("rare_hits").is_none(), "{off}");
    assert!(off.get("archive60_hits").is_none(), "{off}");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // `CORT_MEMORY_PROJECT` is digested: read the stored id back.
    let stored = f.sql("SELECT project FROM project_memory LIMIT 1");
    let project = stored["results"][0]["response"]["result"]["rows"][0][0]["value"]
        .as_str()
        .unwrap()
        .to_string();
    let on = json!({"id":"on1","kind":"on","recorded_at":(now - 200 * DAY).to_string()});
    f.sql(&format!(
        "INSERT INTO project_memory_lifecycle VALUES ('{project}', 'on1', '{on}')"
    ));
    // Nothing rare matches: both zeros are written.
    let fresh = f.row(&["recall", "rowword"]);
    assert_eq!(fresh["rare_hits"], 0, "{fresh}");
    assert_eq!(fresh["archive60_hits"], 0, "{fresh}");

    // One rare for a few days, one rare long enough to have been archived.
    for (id, days) in [("old00001", 30), ("old00002", 100)] {
        let entry = json!({"id":id,"key":id,"claim":"agedword","source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,
            "recorded_at":(now - days * DAY).to_string()});
        f.sql(&format!(
            "INSERT INTO project_memory VALUES ('{project}', '{id}', '{entry}')"
        ));
    }
    let rare = f.row(&["recall", "agedword"]);
    assert_eq!(rare["rare_hits"], 2, "{rare}");
    assert_eq!(rare["archive60_hits"], 1, "{rare}");
}
