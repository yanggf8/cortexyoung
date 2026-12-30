//! The role rows older versions of cort wrote: `cort::role` still reads their bodies, because
//! `cort memory alias` refuses to remove a link that would split one role's history. Nothing
//! writes `project_roles` any more, so every row here is inserted straight into the table.

use cort::memory_store::{self, alias_add_with, alias_remove_with, AliasFrom, Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use cort::role::{self, RoleEventKind};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Shared(Arc<SqliteTransport>);

impl Transport for Shared {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.0.post(url, body, headers)
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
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
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Shared(inner.clone())),
        )
        .unwrap();
        // A read against a brand-new database provisions every table.
        memory_store::alias_list_with(temp.path(), &ledger).unwrap();
        Self {
            temp,
            ledger,
            inner,
        }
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
}

fn claim(id: u64, role: &str, session: &str) -> Value {
    json!({
        "id": format!("{id:016x}"), "kind": "claim", "role": role, "session": session,
        "host": "nuc", "recorded_at": id.to_string(),
    })
}

#[test]
fn old_role_rows_make_an_id_linkable_and_keep_an_alias_from_splitting_them() {
    // Rows under the old id alone: linked, then unlinked, and the row stays.
    let f = Fixture::new();
    f.insert_under(
        OLD,
        json!({"id": "0000000000000001", "kind": "define", "role": "dev", "recorded_at": "1"}),
    );
    let old = || AliasFrom::Project(OLD.into());
    let added = alias_add_with(f.root(), old(), &f.ledger).unwrap();
    assert_eq!(added.outcome, "linked");
    alias_remove_with(f.root(), old(), &f.ledger).unwrap();
    assert_eq!(f.query("SELECT id FROM project_roles").len(), 1);

    for (current, named) in [
        // One role on both sides.
        (claim(2, "dev", "session-a"), "role dev"),
        // One session across two roles.
        (claim(2, "ops", "session-s"), "role session session-s"),
    ] {
        let f = Fixture::new();
        f.insert_under(OLD, claim(1, "dev", "session-s"));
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
fn unknown_kinds_are_read_leniently() {
    let body = r#"{"id":"a000000000000001","kind":"pause","role":"dev","session":"s1","recorded_at":"7","note":"written by a newer cort"}"#;
    let event = role::parse_event(body).unwrap();
    assert_eq!(event.kind, RoleEventKind::Unknown);
    assert_eq!(event.role.as_deref(), Some("dev"));
    assert_eq!(event.recorded_at, "7");
    // A known kind whose fields do not parse is an error, and so is a body that is not JSON.
    assert!(role::parse_event(
        r#"{"id":"x","kind":"define","stale_after":"soon","recorded_at":"1"}"#
    )
    .is_err());
    assert!(role::parse_event(r#"{"id":"x","kind":"claim"}"#).is_err());
    assert!(role::parse_event("not json").is_err());
    // A stored event round-trips through its own serialization.
    let body = r#"{"id":"a000000000000002","kind":"define","role":"coordinator","deputy":true,"stale_after":12,"as":"human","recorded_at":"3"}"#;
    let event = role::parse_event(body).unwrap();
    let back = role::parse_event(&serde_json::to_string(&event).unwrap()).unwrap();
    assert_eq!(back, event);
}

#[test]
fn an_undefine_body_parses_and_an_unknown_kind_still_reads_as_unknown() {
    let body = r#"{"id":"a000000000000009","kind":"undefine","role":"dev","session":"s1","recorded_at":"7"}"#;
    let event = role::parse_event(body).unwrap();
    assert_eq!(event.kind, RoleEventKind::Undefine);
    assert_eq!(event.role.as_deref(), Some("dev"));
    let unknown = role::parse_event(
        r#"{"id":"a000000000000008","kind":"undefine-later","role":"dev","recorded_at":"7"}"#,
    )
    .unwrap();
    assert_eq!(unknown.kind, RoleEventKind::Unknown);
    // A known kind whose fields do not parse is an error, undefine included.
    assert!(role::parse_event(
        r#"{"id":"x","kind":"undefine","stale_after":"soon","recorded_at":"1"}"#
    )
    .is_err());
}
