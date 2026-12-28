use cort::memory_store::{self, Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum Action {
    Fail(u16),
    ForwardThenTimeout,
    ForwardThenFail(u16),
    Sql(String),
    SqlThenFail(String, u16),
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
    fn timeout(
        &self,
        status: u16,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> RemoteError {
        let transport = SqliteTransport::new().unwrap();
        transport.fail_next_status(status);
        transport.post(url, body, headers).unwrap_err()
    }

    fn sql(&self, url: &str, sql: &str, headers: &[(&str, &str)]) {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        self.inner.post(url, body.as_bytes(), headers).unwrap();
    }
}

impl Transport for Wrapped {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        // Fault offsets refer to the read, insert and verification calls, not best-effort DDL.
        if String::from_utf8_lossy(body)
            .contains("CREATE UNIQUE INDEX IF NOT EXISTS project_memory_chain")
        {
            return self.inner.post(url, body, headers);
        }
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
            Some(Action::NeverSent) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_never_sent();
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::Fail(status)) => Err(self.timeout(status, url, body, headers)),
            Some(Action::ForwardThenTimeout) => {
                self.inner.post(url, body, headers)?;
                Err(self.timeout(504, url, body, headers))
            }
            Some(Action::ForwardThenFail(status)) => {
                self.inner.post(url, body, headers)?;
                Err(self.timeout(status, url, body, headers))
            }
            Some(Action::Sql(sql)) => {
                self.sql(url, &sql, headers);
                self.inner.post(url, body, headers)
            }
            Some(Action::SqlThenFail(sql, status)) => {
                self.sql(url, &sql, headers);
                Err(self.timeout(status, url, body, headers))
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

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("decision.md"), "one\ntwo\nthree\n").unwrap();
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
        ] {
            assert!(Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        }
        assert!(Command::new("git")
            .current_dir(root)
            .args(["remote", "add", "origin", "https://example.test/ledger.git"])
            .status()
            .unwrap()
            .success());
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
    fn project(&self) -> String {
        memory_store::project(self.root()).unwrap()
    }
    fn arm(&self, offset: usize, action: Action) {
        let mut control = self.control.lock().unwrap();
        let post = control.posts + offset;
        control.next.push((post, action));
    }
    fn sql(&self, sql: &str) {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
    }
    fn alias(&self, a: &str, b: &str) {
        self.sql(&format!(
            "INSERT INTO project_aliases VALUES ('{a}', '{b}', 'now', 'test')"
        ));
    }
    fn insert(&self, project: &str, entry: &cort::memory::MemoryEntry) {
        let body = serde_json::to_string(entry).unwrap().replace('\'', "''");
        self.sql(&format!(
            "INSERT INTO project_memory VALUES ('{project}', '{}', '{body}')",
            entry.id
        ));
    }
    fn seed_legacy_duplicate(&self) {
        self.sql("DROP INDEX IF EXISTS project_memory_chain");
        let entry: cort::memory::MemoryEntry = serde_json::from_value(json!({"id":"legacy-one","key":"legacy","claim":"A","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"})).unwrap();
        self.insert("unlinked-legacy", &entry);
        let mut other = entry.clone();
        other.id = "legacy-two".into();
        self.insert("unlinked-legacy", &other);
    }
    fn record(
        &self,
        key: &str,
        claim: &str,
        supersedes: Option<&str>,
    ) -> Result<cort::memory::MemoryEntry, LedgerError> {
        memory_store::record_with(
            self.root(),
            key,
            claim,
            Path::new("decision.md"),
            1,
            supersedes,
            &self.ledger,
        )
    }
    /// 2b t3: `record --tag` with raw `<name>=<value>` arguments, as the CLI collects them.
    fn record_tagged(
        &self,
        key: &str,
        claim: &str,
        supersedes: &[String],
        scope: memory_store::RecordScope,
        tags: &[&str],
    ) -> Result<memory_store::RecordedWithTags, LedgerError> {
        let tags: Vec<String> = tags.iter().map(|s| s.to_string()).collect();
        memory_store::record_tagged_optional_with_scope(
            self.root(),
            key,
            claim,
            Some((Path::new("decision.md"), 1)),
            supersedes,
            false,
            &self.ledger,
            scope,
            &tags,
        )
    }
    /// Switch `project`'s lifecycle on with a raw `on` row (the ingest half of
    /// `cort memory lifecycle on`), at a fixed past instant.
    fn lifecycle_on(&self, project: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let at: i128 = i128::try_from(now).unwrap() - 86_400_000_000_000;
        lifecycle_row(
            self,
            project,
            &json!({"id":"on-t3-row","kind":"on","recorded_at":at.to_string()}),
        );
    }
    /// The entry's folded user tags under `project` (2b §2.1's fold, via the one owner).
    fn folded_tags(&self, project: &str, id: &str) -> std::collections::BTreeMap<String, String> {
        let (data, rows) = self.ledger.read_with_lifecycle(project).unwrap();
        let now: i128 = i128::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let view = cort::memory_lifecycle::fold(&data, rows.events, rows.unreadable, now, None);
        view.entries
            .get(id)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    }
    /// How many `tag` lifecycle events stand under `project` in the raw table — the
    /// orphan-leak probe: a refused or ignored insert must leave this at zero new rows.
    fn tag_event_count(&self, project: &str) -> usize {
        let (_, rows) = self.ledger.read_with_lifecycle(project).unwrap();
        rows.events
            .iter()
            .filter(|e| e.kind == cort::memory_lifecycle::Kind::Tag)
            .count()
    }
}

#[test]
fn record_creates_chain_index() {
    let f = Fixture::new();
    f.record("choice", "A", None).unwrap();
    // A second root for the key is ignored only if the index exists.
    let first = f.ledger.read(&f.project()).unwrap().entries.remove(0);
    let mut duplicate = first.clone();
    duplicate.id = "duplicate".into();
    let body = serde_json::to_string(&duplicate)
        .unwrap()
        .replace('\'', "''");
    f.sql(&format!(
        "INSERT OR IGNORE INTO project_memory VALUES ('{}', 'duplicate', '{body}')",
        f.project()
    ));
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
    // Without IF EXISTS this fails unless the index carries this exact name.
    f.sql("DROP INDEX project_memory_chain");
}

#[test]
fn legacy_duplicate_roots_can_be_resolved_without_index() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    let first: cort::memory::MemoryEntry = serde_json::from_value(json!({"id":"first","key":"choice","claim":"A","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"})).unwrap();
    let mut second = first.clone();
    second.id = "second".into();
    f.insert(&f.project(), &first);
    f.insert(&f.project(), &second);
    let result = memory_store::resolve_with(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        1,
        &[first.id, second.id],
        &f.ledger,
    )
    .unwrap();
    assert_eq!(result.resolves.len(), 2);
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 3);
}

fn competing_sql(id: &str) -> String {
    let body = json!({"id":id,"key":"choice","claim":"other","source":"decision.md",
        "source_line":1,"source_sha256":"hash","recorded_at":"1"})
    .to_string()
    .replace('\'', "''");
    format!("INSERT INTO project_memory (project, id, body) SELECT project, '{id}', '{body}' FROM project_memory LIMIT 1")
}

#[test]
fn recall_from_subdirectory_matches_repository_root() {
    let f = Fixture::new();
    f.record("choice", "A", None).unwrap();
    let sub = f.root().join("sub");
    fs::create_dir(&sub).unwrap();
    let top = memory_store::recall_with(f.root(), "choice", &f.ledger).unwrap();
    let nested = memory_store::recall_with(&sub, "choice", &f.ledger).unwrap();
    assert_eq!(top.hits[0].evidence_status, "source_unchanged");
    assert_eq!(nested.hits[0].evidence_status, top.hits[0].evidence_status);
    assert_eq!(
        nested.hits[0].source_line_status,
        top.hits[0].source_line_status
    );
}

#[cfg(unix)]
#[test]
fn record_from_subdirectory_stores_repository_relative_source() {
    let f = Fixture::new();
    let sub = f.root().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("nested.md"), "nested\n").unwrap();
    assert!(Command::new("git")
        .current_dir(f.root())
        .args(["add", "sub/nested.md"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(f.root())
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "nested"
        ])
        .status()
        .unwrap()
        .success());
    let entry = memory_store::record_with(
        &sub,
        "choice",
        "A",
        Path::new("../decision.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(entry.source, "decision.md");
    let nested = memory_store::record_with(
        &sub,
        "nested",
        "B",
        Path::new("nested.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(nested.source, "sub/nested.md");
    // An existing file outside the work tree, reached through a symlink, is refused for where
    // it is, not because it cannot be opened.
    let elsewhere = tempfile::tempdir().unwrap();
    fs::write(elsewhere.path().join("outside.md"), "outside\n").unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("outside.md"), sub.join("escape.md")).unwrap();
    let error = memory_store::record_with(
        &sub,
        "outside",
        "C",
        Path::new("escape.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap_err();
    assert!(
        matches!(error, LedgerError::Message(message) if message.contains("source must be a relative path inside the repository"))
    );
    fs::write(sub.join("nested.md"), "changed\n").unwrap();
    let error = memory_store::record_with(
        &sub,
        "dirty",
        "D",
        Path::new("nested.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap_err();
    assert!(
        matches!(error, LedgerError::Message(message) if message.contains("uncommitted changes"))
    );
}

/// Recall prints sources relative to the top level, so an agent in a subdirectory copies
/// `decision.md` back; that path must still find the top-level file. A file at the path relative to
/// the invoking directory wins, as git would read it.
#[test]
fn record_from_subdirectory_accepts_the_top_level_path_recall_prints() {
    let f = Fixture::new();
    let sub = f.root().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("both.md"), "nested\n").unwrap();
    fs::write(f.root().join("both.md"), "top\n").unwrap();
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "both",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(f.root())
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let record = |key: &str, path: &str| {
        memory_store::record_with(&sub, key, "A", Path::new(path), 1, None, &f.ledger).unwrap()
    };
    assert_eq!(record("top", "decision.md").source, "decision.md");
    assert_eq!(record("nested", "both.md").source, "sub/both.md");
    // Something broken at the invoking path is reported, never swapped for the top-level file.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("gone.md", sub.join("decision.md")).unwrap();
        let error = memory_store::record_with(
            &sub,
            "dangling",
            "A",
            Path::new("decision.md"),
            1,
            None,
            &f.ledger,
        )
        .unwrap_err();
        assert!(
            matches!(&error, LedgerError::Message(m) if m.contains("cannot open source decision.md")),
            "{error:?}"
        );
        // The same for a dangling symlink part-way down: `link/decision.md` through a broken
        // `sub/link` must not become a top-level `link/decision.md`.
        fs::create_dir(f.root().join("link")).unwrap();
        fs::write(f.root().join("link/decision.md"), "top\n").unwrap();
        std::os::unix::fs::symlink("missing-dir", sub.join("link")).unwrap();
        assert!(memory_store::record_with(
            &sub,
            "through",
            "A",
            Path::new("link/decision.md"),
            1,
            None,
            &f.ledger
        )
        .is_err());
    }
}

#[cfg(unix)]
#[test]
fn record_resolves_a_parent_step_after_a_symlink_through_the_filesystem() {
    let f = Fixture::new();
    for dir in ["sub", "a/b"] {
        fs::create_dir_all(f.root().join(dir)).unwrap();
    }
    fs::write(f.root().join("a/decision.md"), "real\n").unwrap();
    fs::write(f.root().join("sub/decision.md"), "lexical\n").unwrap();
    std::os::unix::fs::symlink("../a/b", f.root().join("sub/link")).unwrap();
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "link",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(f.root())
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let sub = f.root().join("sub");
    let entry = memory_store::record_with(
        &sub,
        "choice",
        "A",
        Path::new("link/../decision.md"),
        1,
        None,
        &f.ledger,
    )
    .unwrap();
    // `link` is followed before `..`, as reading the file does: a lexical pop would cite
    // sub/decision.md, a different committed file.
    assert_eq!(entry.source, "a/decision.md");
}

#[test]
fn session_recall_from_payload_subdirectory_checks_repository_source() {
    let f = Fixture::new();
    let entry = f.record("choice", "A", None).unwrap();
    let sub = f.root().join("sub");
    fs::create_dir(&sub).unwrap();
    let db = cort::remote::RemoteDb::new(
        "https://example.test",
        "test",
        Box::new(Wrapped {
            inner: f.inner.clone(),
            control: f.control.clone(),
        }),
    )
    .unwrap();
    let recall = memory_store::session_recall_with(
        &sub,
        &db,
        "self",
        (&f.project(), &f.project()),
        std::time::Instant::now(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i128),
    )
    .unwrap()
    .recall;
    assert_eq!(recall.hits[0].entry.id, entry.id);
    assert_eq!(recall.hits[0].evidence_status, "source_unchanged");
}

#[test]
fn entry_views_preserve_storage_and_other_hit_fields() {
    #[derive(serde::Serialize)]
    struct OldHit<'a> {
        #[serde(flatten)]
        entry: &'a cort::memory::MemoryEntry,
        evidence_status: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_file_changed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_line_status: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_line_now: Option<usize>,
    }
    let f = Fixture::new();
    let unsourced = memory_store::record_optional_with(
        f.root(),
        "unsourced",
        "claim",
        None,
        &[],
        false,
        &f.ledger,
    )
    .unwrap();
    let storage = serde_json::to_value(&unsourced).unwrap();
    for key in ["source", "source_line", "source_sha256"] {
        assert!(storage.get(key).is_some());
    }
    let record_output = cort::memory::entry_view(&unsourced);
    let mut expected_record = storage.clone();
    let fields = expected_record.as_object_mut().unwrap();
    for key in ["source", "source_line", "source_sha256"] {
        fields.remove(key);
    }
    fields.insert(
        "recorded_at_utc".into(),
        record_output["recorded_at_utc"].clone(),
    );
    assert!(record_output["recorded_at_utc"].is_string());
    assert_eq!(record_output, expected_record);

    f.record("sourced", "claim", None).unwrap();
    for hit in memory_store::recall_with(f.root(), "", &f.ledger)
        .unwrap()
        .hits
    {
        let old = OldHit {
            entry: &hit.entry,
            evidence_status: &hit.evidence_status,
            source_file_changed: hit.source_file_changed,
            source_line_status: &hit.source_line_status,
            source_line_now: hit.source_line_now,
        };
        let mut expected = serde_json::to_value(old).unwrap();
        let actual = serde_json::to_value(&hit).unwrap();
        let fields = expected.as_object_mut().unwrap();
        if hit.entry.unsourced {
            for key in ["source", "source_line", "source_sha256"] {
                fields.remove(key);
            }
        } else {
            for key in ["source", "source_line", "source_sha256"] {
                assert!(actual.get(key).is_some());
            }
        }
        assert!(actual["recorded_at_utc"].is_string());
        fields.insert("recorded_at_utc".into(), actual["recorded_at_utc"].clone());
        assert_eq!(actual, expected);
    }
    let mut entry = unsourced;
    entry.recorded_at = "1793345679479001886".into();
    assert_eq!(
        cort::memory::entry_view(&entry)["recorded_at_utc"],
        "2026-10-30T07:34:39Z"
    );
    entry.recorded_at = "not a timestamp".into();
    assert!(cort::memory::entry_view(&entry)
        .get("recorded_at_utc")
        .is_none());
}

#[test]
fn unsourced_entries_supersede_and_conflict() {
    let f = Fixture::new();
    let write = |claim: &str, source: Option<(&Path, usize)>, ids: &[String], replace: bool| {
        memory_store::record_optional_with(
            f.root(),
            "choice",
            claim,
            source,
            ids,
            replace,
            &f.ledger,
        )
        .unwrap()
    };
    let first = write("unsourced", None, &[], false);
    let recall = memory_store::recall_with(f.root(), "choice", &f.ledger).unwrap();
    let hit = &recall.hits[0];
    assert_eq!(hit.evidence_status, "unsourced");
    let value = serde_json::to_value(hit).unwrap();
    assert!(value.get("source_line_status").is_none());
    assert!(value.get("source_file_changed").is_none());
    assert!(first.recorded_machine.is_some() && first.recorded_machine_source.is_some());
    let second = write(
        "sourced",
        Some((Path::new("decision.md"), 1)),
        &[first.id[..8].into()],
        false,
    );
    let third = write("again", None, &[], true);
    assert_eq!(third.supersedes.as_deref(), Some(second.id.as_str()));
    let mut other = first.clone();
    other.id = "other".into();
    other.supersedes = None;
    f.sql("DROP INDEX project_memory_chain");
    f.insert(&memory_store::project(f.root()).unwrap(), &other);
    let recall = memory_store::recall_with(f.root(), "choice", &f.ledger).unwrap();
    assert!(recall
        .hits
        .iter()
        .all(|hit| hit.evidence_status == "conflict"));
    let ids = vec![third.id[..8].into(), other.id];
    let resolved = write("resolved", None, &ids, false);
    assert_eq!(resolved.resolves.len(), 2);
}

#[test]
fn round_trip_and_supersedes_chain() {
    let f = Fixture::new();
    let a = f.record("choice", "A", None).unwrap();
    let b = f.record("choice", "B", Some(&a.id)).unwrap();
    let c = f.record("choice", "C", Some(&b.id)).unwrap();
    let rows = f.ledger.read(&f.project()).unwrap();
    assert_eq!(rows.entries.len(), 3);
    assert_eq!(c.supersedes.as_deref(), Some(b.id.as_str()));
}

#[test]
fn supersedes_prefixes_are_resolved_and_validated() {
    let f = Fixture::new();
    let first = f.record("choice", "A", None).unwrap();
    let next = f.record("choice", "B", Some(&first.id[..8])).unwrap();
    assert_eq!(next.supersedes.as_deref(), Some(first.id.as_str()));
    assert!(matches!(
        f.record("choice", "C", Some(&next.id[..7])),
        Err(LedgerError::Message(_))
    ));
    assert!(matches!(
        f.record("choice", "C", Some("ffffffffffffffff")),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    let mut other = next.clone();
    other.id = format!("{}{}", &first.id[..8], "0".repeat(56));
    if other.id == first.id {
        other.id.replace_range(63..64, "1");
    }
    other.key = "other".into();
    other.supersedes = None;
    f.insert(&f.project(), &other);
    let Err(LedgerError::Message(message)) = f.record("choice", "C", Some(&first.id[..8])) else {
        panic!("expected ambiguity")
    };
    assert!(message.contains(&first.id) && message.contains(&other.id));
}

#[test]
fn active_entry_refusal_names_id() {
    let f = Fixture::new();
    let first = f.record("choice", "A", None).unwrap();
    let Err(LedgerError::Message(message)) = f.record("choice", "B", None) else {
        panic!("expected refusal")
    };
    assert!(message.contains(&first.id) && message.contains("--replace"));
}

#[test]
fn replace_and_repeated_supersedes_resolve_conflict() {
    let f = Fixture::new();
    let write = |ids: &[String], replace| {
        memory_store::record_options_with(
            f.root(),
            "choice",
            "new",
            Path::new("decision.md"),
            1,
            ids,
            replace,
            &f.ledger,
        )
    };
    assert!(
        matches!(write(&[], true), Err(LedgerError::Message(message)) if message.contains("drop --replace"))
    );
    let first = f.record("choice", "old", None).unwrap();
    assert!(
        matches!(write(std::slice::from_ref(&first.id), true), Err(LedgerError::Message(message)) if message.contains("conflicts"))
    );
    let replacement = write(&[], true).unwrap();
    assert_eq!(replacement.supersedes.as_deref(), Some(first.id.as_str()));
    let mut other = first.clone();
    other.id = "a".repeat(64);
    other.claim = "competing".into();
    f.sql("DROP INDEX project_memory_chain");
    f.insert(&f.project(), &other);
    let Err(LedgerError::Message(message)) = write(&[], true) else {
        panic!("expected conflict")
    };
    assert!(
        message.contains(&replacement.id)
            && message.contains(&other.id)
            && message.contains("--supersedes")
    );
    let ids = vec![replacement.id[..8].to_string(), other.id[..8].to_string()];
    assert!(
        matches!(write(&[ids[0].clone(), ids[0].clone()], false), Err(LedgerError::Message(message)) if message.contains("exactly once"))
    );
    let resolved = write(&ids, false).unwrap();
    let mut expected = vec![replacement.id, other.id];
    expected.sort();
    assert_eq!(resolved.resolves, expected);
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!(status.active_entries, 1);
}

#[test]
fn global_record_lands_under_global_project_and_explicit_recall_merges_it_labelled() {
    use memory_store::RecordScope;
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let g = memory_store::record_optional_with_scope(
        f.root(),
        "choice",
        "G",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    assert_eq!(g.origin_project.as_deref(), Some(f.project().as_str()));
    assert_eq!(g.origin_entry, None);
    assert!(serde_json::to_value(&g)
        .unwrap()
        .get("origin_project")
        .is_some());
    // Read back under the stored global id (the `--project <stored-id>` spelling).
    let rows = f.ledger.read(&global).unwrap();
    assert_eq!(rows.entries.len(), 1);
    assert_eq!(rows.entries[0].id, g.id);
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
    // a1/a3: the same key in project scope is an independent entry. The raw project
    // ledger still holds only the project row, but explicit recall (t3) merges the
    // global hit after it, labelled, with no conflict on either side.
    let p = f.record("choice", "P", None).unwrap();
    assert!(serde_json::to_value(&p)
        .unwrap()
        .get("origin_project")
        .is_none());
    let recall = memory_store::recall_with(f.root(), "choice", &f.ledger).unwrap();
    let ids: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
    assert_eq!(ids, [p.id.as_str(), g.id.as_str()]);
    assert!(recall.hits[0].scope.is_none());
    assert_eq!(recall.hits[1].scope.as_deref(), Some("global"));
    assert_eq!(
        recall.hits[1].origin_project.as_deref(),
        Some(f.project().as_str())
    );
    assert!(recall.hits.iter().all(|h| h.evidence_status != "conflict"));
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!(status.global_entries, 1);
    assert_eq!(status.active_entries, 1);
    assert!(!status.project_ids.contains(&global));
}

#[test]
fn global_replace_and_key_taken_stay_in_global_scope() {
    use memory_store::RecordScope;
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let write_global = |claim: &str, replace: bool| {
        memory_store::record_optional_with_scope(
            f.root(),
            "choice",
            claim,
            None,
            &[],
            replace,
            &f.ledger,
            RecordScope::Global,
        )
    };
    let p = f.record("choice", "P", None).unwrap();
    let g = write_global("G", false).unwrap();
    // The global key-taken refusal names the global entry, exactly as a project one does.
    let Err(LedgerError::Message(message)) = write_global("G2", false) else {
        panic!("expected the global key-taken refusal")
    };
    assert!(message.contains(&g.id) && message.contains("--replace"));
    // --replace in global scope supersedes only the global entry.
    let g2 = write_global("G2", true).unwrap();
    assert_eq!(g2.supersedes.as_deref(), Some(g.id.as_str()));
    let active = |project: &str| {
        let ledger = f.ledger.read(project).unwrap();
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
        ledger
            .entries
            .iter()
            .filter(|e| !replaced.contains(e.id.as_str()))
            .map(|e| e.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(active(&global), vec![g2.id.clone()]);
    assert_eq!(active(&f.project()), vec![p.id.clone()]);
    // And a project --replace leaves the global ledger alone.
    let p2 = memory_store::record_options_with(
        f.root(),
        "choice",
        "P2",
        Path::new("decision.md"),
        1,
        &[],
        true,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(p2.supersedes.as_deref(), Some(p.id.as_str()));
    assert_eq!(active(&global), vec![g2.id.clone()]);
    // global_entries counts active globals after the fold, not raw rows.
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!(status.global_entries, 1);
}

#[test]
fn cross_scope_supersede_is_refused_and_writes_nothing() {
    use memory_store::RecordScope;
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let g = memory_store::record_optional_with_scope(
        f.root(),
        "choice",
        "G",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    let p = f.record("choice", "P", None).unwrap();
    // A project record cannot supersede a global id, nor the reverse (§5.2).
    assert!(matches!(
        f.record("choice", "X", Some(&g.id)),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    assert!(matches!(
        memory_store::record_optional_with_scope(
            f.root(),
            "choice",
            "X",
            None,
            std::slice::from_ref(&p.id),
            false,
            &f.ledger,
            RecordScope::Global,
        ),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
    assert_eq!(f.ledger.read(&global).unwrap().entries.len(), 1);
}

#[test]
fn global_multi_supersede_resolves_in_global_scope_only() {
    use memory_store::RecordScope;
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let g1 = memory_store::record_optional_with_scope(
        f.root(),
        "choice",
        "G1",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    let mut other = g1.clone();
    other.id = "b".repeat(64);
    other.claim = "competing".into();
    f.sql("DROP INDEX project_memory_chain");
    f.insert(&global, &other);
    let ids = vec![g1.id[..8].to_string(), other.id[..8].to_string()];
    // The same ids named without global scope refuse in the caller's ledger (a15).
    assert!(matches!(
        memory_store::record_optional_with(
            f.root(),
            "choice",
            "resolved",
            None,
            &ids,
            false,
            &f.ledger,
        ),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
    // `cort memory resolve --scope global` resolves inside the global ledger only.
    let resolved = memory_store::resolve_with_scope(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        1,
        &ids,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    assert_eq!(resolved.resolves.len(), 2);
    assert_eq!(
        resolved.origin_project.as_deref(),
        Some(f.project().as_str())
    );
    let globals = f.ledger.read(&global).unwrap();
    assert_eq!(globals.entries.len(), 3);
    assert!(resolved.resolves.contains(&g1.id) && resolved.resolves.contains(&other.id));
    assert!(globals.entries.iter().any(|e| e.id == resolved.id));
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!(status.global_entries, 1);
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
    // The record path's >=2 branch resolves in global scope too.
    let s1 = memory_store::record_optional_with_scope(
        f.root(),
        "second",
        "S1",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    let mut s_other = s1.clone();
    s_other.id = "c".repeat(64);
    s_other.claim = "competing".into();
    f.insert(&global, &s_other);
    let s_ids = vec![s1.id[..8].to_string(), s_other.id[..8].to_string()];
    let s_resolved = memory_store::record_optional_with_scope(
        f.root(),
        "second",
        "S resolved",
        None,
        &s_ids,
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    assert_eq!(s_resolved.resolves.len(), 2);
    assert_eq!(
        s_resolved.origin_project.as_deref(),
        Some(f.project().as_str())
    );
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn alias_touching_global_project_is_refused() {
    use memory_store::{AliasFrom, RecordScope};
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    memory_store::record_optional_with_scope(
        f.root(),
        "choice",
        "G",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    for refusal in [
        memory_store::alias_add_with(f.root(), AliasFrom::Project(global.clone()), &f.ledger),
        memory_store::alias_remove_with(f.root(), AliasFrom::Project(global.clone()), &f.ledger),
    ] {
        assert!(matches!(
            refusal,
            Err(LedgerError::Refused {
                code: "memory_alias_global",
                ..
            })
        ));
    }
    // No component read reaches the global row from the project seed.
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn globalize_copies_verbatim_and_stamps_origin() {
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    // A sourced origin: every source field rides to the global copy verbatim (a2).
    let origin = f.record("choice", "A claim", None).unwrap();
    let origin_body = serde_json::to_string(&origin).unwrap();
    let out = memory_store::globalize_with(f.root(), &f.ledger, &origin.id[..8], None).unwrap();
    let g = &out.entry;
    assert_ne!(g.id, origin.id);
    assert_eq!(out.origin_id, origin.id);
    assert_eq!(out.origin_key, "choice");
    assert_eq!(out.origin_project, f.project());
    assert_eq!(g.key, origin.key);
    assert_eq!(g.claim, origin.claim);
    assert_eq!(g.source, origin.source);
    assert_eq!(g.source_line, origin.source_line);
    assert_eq!(g.source_sha256, origin.source_sha256);
    assert_eq!(g.source_line_sha256, origin.source_line_sha256);
    assert_eq!(g.unsourced, origin.unsourced);
    assert_eq!(g.supersedes, None);
    assert!(g.resolves.is_empty());
    assert_eq!(g.origin_project.as_deref(), Some(f.project().as_str()));
    assert_eq!(g.origin_entry.as_deref(), Some(origin.id.as_str()));
    assert!(g.recorded_machine.is_some());
    assert!(g.recorded_at.parse::<i128>().is_ok());
    // The origin entry is untouched, byte for byte; the lesson now lives twice.
    let projects = f.ledger.read(&f.project()).unwrap();
    assert_eq!(projects.entries.len(), 1);
    assert_eq!(
        serde_json::to_string(&projects.entries[0]).unwrap(),
        origin_body
    );
    let globals = f.ledger.read(&global).unwrap();
    assert_eq!(globals.entries.len(), 1);
    assert_eq!(globals.entries[0].id, g.id);
    // The §3 outcome and its lean line.
    let payload = out.to_json();
    assert_eq!(payload["outcome"], "globalized");
    assert_eq!(payload["entry"]["id"], g.id);
    assert_eq!(payload["origin"]["id"], origin.id);
    assert_eq!(payload["origin"]["project"], f.project());
    assert_eq!(payload["origin"]["key"], "choice");
    assert_eq!(
        memory_store::render_globalize_lean(&payload),
        format!("globalized {} from {}\n", &g.id[..8], &origin.id[..8])
    );
    // An unsourced origin globalizes verbatim too.
    let bare = memory_store::record_optional_with(
        f.root(),
        "bare",
        "B claim",
        None,
        &[],
        false,
        &f.ledger,
    )
    .unwrap();
    let out = memory_store::globalize_with(f.root(), &f.ledger, &bare.id, None).unwrap();
    assert!(out.entry.unsourced);
    assert_eq!(out.entry.source, bare.source);
    assert_eq!(out.entry.source_sha256, bare.source_sha256);
    assert_eq!(out.entry.source_line_sha256, bare.source_line_sha256);
    assert_eq!(out.entry.claim, bare.claim);
}

#[test]
fn globalize_claim_override_reshapes_only_the_global_copy() {
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let origin = f.record("choice", "one line", None).unwrap();
    // A blank override is refused before anything is written.
    for blank in ["", "   "] {
        assert!(matches!(
            memory_store::globalize_with(f.root(), &f.ledger, &origin.id, Some(blank)),
            Err(LedgerError::Message(message)) if message.contains("nonempty")
        ));
    }
    assert!(f.ledger.read(&global).unwrap().entries.is_empty());
    let out =
        memory_store::globalize_with(f.root(), &f.ledger, &origin.id, Some("  reshaped claim  "))
            .unwrap();
    assert_eq!(out.entry.claim, "reshaped claim");
    assert_eq!(out.entry.key, origin.key);
    // The origin entry keeps its own claim, untouched.
    let projects = f.ledger.read(&f.project()).unwrap();
    assert_eq!(projects.entries[0].claim, "one line");
    let globals = f.ledger.read(&global).unwrap();
    assert_eq!(globals.entries[0].claim, "reshaped claim");
}

#[test]
fn globalize_stamps_the_supplying_rows_own_project_under_an_alias() {
    let f = Fixture::new();
    let a = f.project();
    let entry = f.record("choice", "A", None).unwrap();
    // The row now lives only under "B"; the caller reaches it through the a<->B alias, so
    // the honest origin_project is "B", never the caller's aliased id `a` (a2).
    f.sql(&format!(
        "DELETE FROM project_memory WHERE project = '{a}' AND id = '{}'",
        entry.id
    ));
    f.insert("B", &entry);
    f.alias(&a, "B");
    assert_eq!(f.ledger.read(&a).unwrap().entries.len(), 1);
    let out = memory_store::globalize_with(f.root(), &f.ledger, &entry.id, None).unwrap();
    assert_eq!(out.origin_project, "B");
    assert_eq!(out.entry.origin_project.as_deref(), Some("B"));
    assert_eq!(out.entry.origin_entry.as_deref(), Some(entry.id.as_str()));
}

#[test]
fn globalize_refusals_name_their_next_step_and_write_nothing() {
    use memory_store::RecordScope;
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    // Unknown and malformed ids keep today's resolution refusal.
    for (id, code) in [
        ("deadbeef", "memory_id_unknown"),
        ("not hex!", "memory_id_unknown"),
    ] {
        assert!(matches!(
            memory_store::globalize_with(f.root(), &f.ledger, id, None),
            Err(LedgerError::Refused { code: c, .. }) if c == code
        ));
    }
    // An ambiguous prefix names its matches.
    let base = f.record("amb0", "base", None).unwrap();
    for (suffix, key) in [("a", "amb1"), ("b", "amb2")] {
        let mut e = base.clone();
        e.id = format!("abcdef01{}", suffix.repeat(56));
        e.key = key.into();
        f.insert(&f.project(), &e);
    }
    assert!(matches!(
        memory_store::globalize_with(f.root(), &f.ledger, "abcdef01", None),
        Err(LedgerError::Refused { code: "memory_id_ambiguous", detail, .. })
            if detail["matches"].as_array().is_some_and(|m| m.len() == 2)
    ));
    // A superseded id names its successor.
    let first = f.record("succ", "v1", None).unwrap();
    let second = f.record("succ", "v2", Some(&first.id)).unwrap();
    assert!(matches!(
        memory_store::globalize_with(f.root(), &f.ledger, &first.id, None),
        Err(LedgerError::Refused { code: "memory_entry_superseded", detail, .. })
            if detail["successor"] == second.id
    ));
    // A key that already has an active global entry refuses `memory_key_taken`, naming the
    // global id and the correcting command; `globalize` never supersedes for the author.
    let p = f.record("shared", "P", None).unwrap();
    let g = memory_store::record_optional_with_scope(
        f.root(),
        "shared",
        "G",
        None,
        &[],
        false,
        &f.ledger,
        RecordScope::Global,
    )
    .unwrap();
    assert!(matches!(
        memory_store::globalize_with(f.root(), &f.ledger, &p.id, None),
        Err(LedgerError::Refused { code: "memory_key_taken", message, detail })
            if detail["existing_id"] == g.id
                && message.contains(&g.id)
                && message.contains("--scope global --supersedes")
    ));
    // Globalizing an already-global entry is its own named refusal.
    assert!(matches!(
        memory_store::globalize_with(f.root(), &f.ledger, &g.id, None),
        Err(LedgerError::Refused { code: "memory_already_global", detail, .. })
            if detail["id"] == g.id
    ));
    // Nothing was written by any refusal above: still exactly the one direct global.
    let globals = f.ledger.read(&global).unwrap();
    assert_eq!(globals.entries.len(), 1);
    assert_eq!(globals.entries[0].id, g.id);
}

#[test]
fn globalize_refuses_a_hidden_origin() {
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let origin = f.record("choice", "A", None).unwrap();
    cort::lifecycle_store::switch_with(f.root(), &f.ledger, true, None).unwrap();
    cort::lifecycle_store::act_with(
        f.root(),
        &f.ledger,
        cort::lifecycle_store::Verb::Archive,
        &origin.id,
        cort::lifecycle_store::Release::default(),
        None,
    )
    .unwrap();
    assert!(matches!(
        memory_store::globalize_with(f.root(), &f.ledger, &origin.id, None),
        Err(LedgerError::Refused { code: "memory_entry_hidden", message, detail })
            if detail["state"] == "archived" && message.contains("restore it first")
    ));
    assert!(f.ledger.read(&global).unwrap().entries.is_empty());
}

#[test]
fn alias_components_are_bidirectional_transitive_and_cycle_safe() {
    let f = Fixture::new();
    let a = f.project();
    let entry = f.record("one", "A", None).unwrap();
    let mut b_entry = entry.clone();
    b_entry.id = "b-id".into();
    b_entry.key = "two".into();
    f.insert("B", &b_entry);
    assert_eq!(f.ledger.read(&a).unwrap().entries.len(), 1);
    assert_eq!(f.ledger.read("B").unwrap().entries.len(), 1);
    f.alias(&a, "B");
    assert_eq!(f.ledger.read(&a).unwrap().entries.len(), 2);
    assert_eq!(f.ledger.read("B").unwrap().entries.len(), 2);
    let mut c_entry = entry.clone();
    c_entry.id = "c-id".into();
    c_entry.key = "three".into();
    f.insert("C", &c_entry);
    f.alias("B", "C");
    f.alias("B", &a);
    assert_eq!(f.ledger.read("C").unwrap().entries.len(), 3);
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!(status.project_ids, vec![a, "B".into(), "C".into()]);
    assert_eq!((status.total_entries, status.active_entries), (3, 3));
    assert!(status.conflicts.is_empty());
}

#[test]
fn alias_add_guards_transitive_and_reverse_links() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let entry = f.record("one", "A", None).unwrap();
    let add =
        |id: &str| memory_store::alias_add_with(f.root(), AliasFrom::Project(id.into()), &f.ledger);
    assert!(
        matches!(add(&current), Err(LedgerError::Message(message)) if message.contains("itself"))
    );
    assert!(
        matches!(add("empty"), Err(LedgerError::Message(message)) if message.contains("URL may be wrong") && message.contains("--from-project") && message.contains("cort memory status"))
    );
    f.insert("A", &entry);
    f.alias("A", "B");
    assert_eq!(add("B").unwrap().outcome, "linked");
    assert_eq!(add("B").unwrap().outcome, "already_linked");
    // A reaches the current id only through B: still linked, and no second row.
    assert_eq!(add("A").unwrap().outcome, "already_linked");
    let list = memory_store::alias_list_with(f.root(), &f.ledger).unwrap();
    assert_eq!(list.aliases.len(), 2);
    let mut expected = vec![(current.as_str(), 1), ("A", 1), ("B", 0)];
    expected.sort();
    assert_eq!(
        list.projects
            .iter()
            .map(|p| (p.project_id.as_str(), p.row_count))
            .collect::<Vec<_>>(),
        expected
    );
    let g = Fixture::new();
    let id = g.project();
    let row = g.record("one", "A", None).unwrap();
    g.insert("old", &row);
    g.alias(&id, "old");
    assert_eq!(
        memory_store::alias_add_with(g.root(), AliasFrom::Project("old".into()), &g.ledger)
            .unwrap()
            .outcome,
        "already_linked"
    );
    assert_eq!(
        memory_store::alias_list_with(g.root(), &g.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
}

#[test]
fn alias_remote_normalization_and_write_outcomes() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let row = f.record("one", "A", None).unwrap();
    // Derive the remote id using the same origin path as production.
    let other = Fixture::new();
    assert!(Command::new("git")
        .current_dir(other.root())
        .args([
            "remote",
            "set-url",
            "origin",
            "https://github.com/example/old.git"
        ])
        .status()
        .unwrap()
        .success());
    let old = other.project();
    f.insert(&old, &row);
    f.arm(2, Action::ForwardThenTimeout);
    let linked = memory_store::alias_add_with(
        f.root(),
        AliasFrom::Remote("git@github.com:example/old.git".into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(linked.outcome, "linked");
    assert!(linked.compatibility_note.is_some());
    assert_eq!(linked.old_project, old);
    let repeat = memory_store::alias_add_with(
        f.root(),
        AliasFrom::Remote("https://github.com/example/old.git".into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(repeat.outcome, "already_linked");
    f.insert("another", &row);
    f.arm(2, Action::Fail(504));
    assert!(matches!(
        memory_store::alias_add_with(f.root(), AliasFrom::Project("another".into()), &f.ledger),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Timeout
        })
    ));
}

#[test]
fn alias_add_race_with_reverse_insert_reports_already_linked() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old", &row);
    f.arm(
        2,
        Action::Sql(format!(
            "INSERT INTO project_aliases VALUES ('{current}', 'old', 'now', 'test')"
        )),
    );
    let result =
        memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
            .unwrap();
    assert_eq!(result.outcome, "already_linked");
    assert!(result.compatibility_note.is_none());
    let aliases = memory_store::alias_list_with(f.root(), &f.ledger)
        .unwrap()
        .aliases;
    assert_eq!(aliases.len(), 1);
    assert_eq!(
        (&aliases[0].old_project, &aliases[0].new_project),
        (&current, &"old".to_string())
    );
}

/// Two machines adding the same link: the second insert finds the row instead of hitting the
/// primary key, so it reports `already_linked` rather than `not_recorded`.
#[test]
fn alias_add_race_with_same_direction_insert_reports_already_linked() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old", &row);
    f.arm(
        2,
        Action::Sql(format!(
            "INSERT INTO project_aliases VALUES ('old', '{current}', 'now', 'test')"
        )),
    );
    let result =
        memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
            .unwrap();
    assert_eq!(result.outcome, "already_linked");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
}

#[test]
fn alias_add_timeout_settles_when_reverse_row_exists() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old", &row);
    f.arm(
        2,
        Action::SqlThenFail(
            format!("INSERT INTO project_aliases VALUES ('{current}', 'old', 'now', 'test')"),
            504,
        ),
    );
    let result =
        memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
            .unwrap();
    assert_eq!(result.outcome, "linked");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
}

#[test]
fn alias_remove_deletes_duplicate_directions() {
    use memory_store::AliasFrom;
    for timeout in [false, true] {
        let f = Fixture::new();
        let current = f.project();
        let row = f.record("one", "A", None).unwrap();
        let mut old_row = row.clone();
        old_row.id = "old-id".into();
        old_row.key = "old-key".into();
        f.insert("old", &old_row);
        f.alias("old", &current);
        f.alias(&current, "old");
        assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 2);
        if timeout {
            f.arm(2, Action::ForwardThenTimeout);
        }
        let result =
            memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
                .unwrap();
        assert_eq!(result.outcome, "removed");
        assert!(memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .is_empty());
        let entries = f.ledger.read(&current).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, row.id);
    }
}

/// Another machine changes one direction between the snapshot and the DELETE: the count no
/// longer matches, but the unlink still succeeded, so it is reported as `removed`.
#[test]
fn alias_remove_settles_a_concurrent_change_of_one_direction() {
    use memory_store::AliasFrom;
    for reverse_added in [false, true] {
        let f = Fixture::new();
        let current = f.project();
        let row = f.record("one", "A", None).unwrap();
        let mut old_row = row.clone();
        old_row.id = "old-id".into();
        old_row.key = "old-key".into();
        f.insert("old", &old_row);
        f.alias("old", &current);
        let race = if reverse_added {
            format!("INSERT INTO project_aliases VALUES ('{current}', 'old', 'now', 'test')")
        } else {
            f.alias(&current, "old");
            format!(
                "DELETE FROM project_aliases WHERE old_project = '{current}' AND new_project = 'old'"
            )
        };
        f.arm(2, Action::Sql(race));
        let result =
            memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
                .unwrap();
        assert_eq!(result.outcome, "removed", "reverse_added={reverse_added}");
        assert!(memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .is_empty());
    }
}

#[test]
fn alias_remove_both_directions_and_timeout() {
    use memory_store::AliasFrom;
    for reverse in [false, true] {
        let f = Fixture::new();
        let current = f.project();
        let row = f.record("one", "A", None).unwrap();
        f.insert("old", &row);
        if reverse {
            f.alias(&current, "old");
        } else {
            f.alias("old", &current);
        }
        f.arm(2, Action::ForwardThenTimeout);
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
            .unwrap();
        assert!(memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .is_empty());
        assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 1);
        assert_eq!(f.ledger.read("old").unwrap().entries.len(), 1);
        assert!(
            matches!(memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger), Err(LedgerError::Message(message)) if message.contains("not linked"))
        );
    }
}

#[test]
fn alias_add_reports_unknown_and_remove_retries_a_lost_reply() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old", &row);
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::Fail(503));
    assert!(matches!(
        memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger),
        Err(LedgerError::OutcomeUnknown {
            kind: cort::remote::ErrorKind::Timeout,
            ..
        })
    ));
    // #33 r2: the DELETE's reply is lost and the pair read finds the edge still linked -- the
    // add above committed it -- so the bounded retry deletes it instead of answering an
    // unverifiable `NotRecorded`.
    f.arm(2, Action::Fail(504));
    let removed =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger)
            .unwrap();
    assert_eq!(removed.outcome, "removed");
    assert!(memory_store::alias_list_with(f.root(), &f.ledger)
        .unwrap()
        .aliases
        .is_empty());
}

#[test]
fn alias_remove_allows_a_reference_stored_on_both_sides() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let first = f.record("choice", "old", None).unwrap();
    f.insert("old", &first);
    f.alias("old", &current);
    f.record("choice", "new", Some(&first.id)).unwrap();
    // The superseded id stays under the current project, so splitting the component strands nothing.
    memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger).unwrap();
    assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 2);
    assert_eq!(f.ledger.read("old").unwrap().entries.len(), 1);
}

#[test]
fn alias_remove_refuses_cross_component_supersede_and_resolve() {
    use memory_store::AliasFrom;
    for resolution in [false, true] {
        let f = Fixture::new();
        let current = f.project();
        let first = f.record("choice", "old", None).unwrap();
        f.insert("old", &first);
        f.sql(&format!(
            "DELETE FROM project_memory WHERE project = '{current}'"
        ));
        f.alias("old", &current);
        f.alias(&current, "old");
        if resolution {
            let mut second = first.clone();
            second.id = "second".into();
            second.claim = "other".into();
            f.insert(&current, &second);
            memory_store::resolve_with(
                f.root(),
                "choice",
                "resolved",
                Path::new("decision.md"),
                1,
                &[first.id.clone(), second.id],
                &f.ledger,
            )
            .unwrap();
        } else {
            f.record("choice", "new", Some(&first.id)).unwrap();
        }
        assert!(
            matches!(memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &f.ledger), Err(LedgerError::Message(message)) if message.contains("alias_in_use") && message.contains(&first.id))
        );
        assert_eq!(
            memory_store::alias_list_with(f.root(), &f.ledger)
                .unwrap()
                .aliases
                .len(),
            2
        );
    }
}

#[test]
fn alias_repairs_missing_superseded_id_after_race() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    let old = f.record("choice", "old", None).unwrap();
    f.insert("old", &old);
    f.sql(&format!(
        "DELETE FROM project_memory WHERE project = '{current}'"
    ));
    let mut newer = old.clone();
    newer.id = "newer".into();
    newer.claim = "new".into();
    newer.supersedes = Some(old.id.clone());
    f.insert(&current, &newer);
    assert!(
        matches!(f.ledger.read(&current), Err(LedgerError::Message(message)) if message.contains("supersedes missing id") && message.contains("cort memory alias add"))
    );
    memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger).unwrap();
    assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 2);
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
/// DELETE-post's 1-based ordinal just before the DELETE is forwarded (#33).
type RacingWrite = Arc<Mutex<Box<dyn FnMut(usize) + Send + Sync>>>;

/// Runs another machine's write just before each alias-removal DELETE is forwarded (#33): the
/// write lands between this machine's snapshot read and its DELETE. `deletes` counts the
/// DELETE-carrying posts, so a test can tell a guarded first attempt from a second one.
struct Racing {
    inner: Arc<SqliteTransport>,
    write: RacingWrite,
    deletes: Arc<Mutex<usize>>,
}

impl Transport for Racing {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("DELETE FROM project_aliases") {
            let nth = {
                let mut deletes = self.deletes.lock().unwrap();
                *deletes += 1;
                *deletes
            };
            (self.write.lock().unwrap())(nth);
        }
        self.inner.post(url, body, headers)
    }
}

/// A ledger over the fixture's database whose every alias-removal DELETE is preceded by
/// `write`, called with the DELETE's 1-based ordinal. The DELETE-post count comes back.
fn racing_ledger(
    inner: &Arc<SqliteTransport>,
    write: Box<dyn FnMut(usize) + Send + Sync>,
) -> (Ledger, Arc<Mutex<usize>>) {
    let deletes = Arc::new(Mutex::new(0));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Racing {
            inner: inner.clone(),
            write: Arc::new(Mutex::new(write)),
            deletes: deletes.clone(),
        }),
    )
    .unwrap();
    (ledger, deletes)
}

/// Runs another machine's write, forwards the first alias-removal DELETE (so the statement
/// really runs and, guard refused, matches nothing), then loses the reply as a timeout would
/// (#33 r2, defect 2). Every later post is forwarded untouched.
struct LostReply {
    inner: Arc<SqliteTransport>,
    write: RacingWrite,
    hijacked: Mutex<bool>,
}

impl Transport for LostReply {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("DELETE FROM project_aliases")
            && !*self.hijacked.lock().unwrap()
        {
            *self.hijacked.lock().unwrap() = true;
            (self.write.lock().unwrap())(1);
            self.inner.post(url, body, headers)?;
            let timeout = SqliteTransport::new().unwrap();
            timeout.fail_next_status(504);
            Err(timeout.post(url, body, headers).unwrap_err())
        } else {
            self.inner.post(url, body, headers)
        }
    }
}

/// #33: another machine's record between the remove's snapshot read and its DELETE. The old
/// code sent the DELETE unconditionally: the unlink succeeded, the superseded id stayed on the
/// far side, and the current project's ledger then failed every read with `supersedes missing id`.
#[test]
fn alias_remove_race_with_record_refuses_and_keeps_ledger_readable() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    // E1, recorded through the real path, then living only under the old id.
    let e1 = f.record("choice", "old", None).unwrap();
    f.sql(&format!(
        "UPDATE project_memory SET project = 'old' WHERE id = '{}'",
        e1.id
    ));
    f.alias("old", &current);
    assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 1);
    // The other machine's write: E2 under the current project, superseding E1, through the
    // real record path on a second Ledger over the same database.
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let superseded = e1.id.clone();
    let (racing, deletes) = racing_ledger(
        &f.inner,
        Box::new(move |nth| {
            assert_eq!(nth, 1, "the write lands before the first DELETE only");
            let second = Ledger::with_transport(
                "https://example.test",
                "test",
                Box::new(Plain(inner.clone())),
            )
            .unwrap();
            memory_store::record_with(
                &root,
                "choice",
                "new",
                Path::new("decision.md"),
                1,
                Some(&superseded),
                &second,
            )
            .unwrap();
        }),
    );
    let refused =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &racing);
    // With the edge intact E2's supersession still resolves through it.
    let read = f.ledger.read(&current).expect("the ledger must still read");
    assert_eq!(read.entries.len(), 2);
    let message = match refused {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(message.starts_with("alias_in_use"), "{message}");
    assert!(message.contains(&e1.id), "{message}");
    assert_eq!(*deletes.lock().unwrap(), 1);
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
}

/// #33: a concurrent write that crosses nothing still guards the first DELETE off; the retry
/// reads a fresh snapshot, finds no crossing, and the second DELETE removes the edge.
#[test]
fn alias_remove_unrelated_concurrent_write_succeeds_after_retry() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias("old", &current);
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let (racing, deletes) = racing_ledger(
        &f.inner,
        Box::new(move |nth| {
            if nth > 1 {
                return;
            }
            // An unrelated entry under the current project: a new key, no references.
            let second = Ledger::with_transport(
                "https://example.test",
                "test",
                Box::new(Plain(inner.clone())),
            )
            .unwrap();
            memory_store::record_with(
                &root,
                "unrelated",
                "elsewhere",
                Path::new("decision.md"),
                2,
                None,
                &second,
            )
            .unwrap();
        }),
    );
    let removed =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &racing)
            .unwrap();
    assert_eq!(removed.outcome, "removed");
    // The guard refused the first DELETE; only the retry's landed.
    assert_eq!(*deletes.lock().unwrap(), 2);
    assert!(memory_store::alias_list_with(f.root(), &f.ledger)
        .unwrap()
        .aliases
        .is_empty());
    let entries = f.ledger.read(&current).unwrap().entries;
    assert_eq!(entries.len(), 2);
}

/// #33: a write before every DELETE keeps the component from ever holding still; after the
/// last attempt the remove answers `alias_changed`, the edge intact and the ledger readable.
#[test]
fn alias_remove_write_on_every_attempt_reports_alias_changed() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias("old", &current);
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let (racing, deletes) = racing_ledger(
        &f.inner,
        Box::new(move |nth| {
            // A fresh unrelated entry per attempt: nothing ever crosses, but the row counts
            // never match the snapshot the attempt read.
            let second = Ledger::with_transport(
                "https://example.test",
                "test",
                Box::new(Plain(inner.clone())),
            )
            .unwrap();
            memory_store::record_with(
                &root,
                &format!("unrelated-{nth}"),
                "elsewhere",
                Path::new("decision.md"),
                2,
                None,
                &second,
            )
            .unwrap();
        }),
    );
    let refused = match memory_store::alias_remove_with(
        f.root(),
        AliasFrom::Project("old".into()),
        &racing,
    ) {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_changed, got {other:?}"),
    };
    assert!(refused.starts_with("alias_changed"), "{refused}");
    assert_eq!(*deletes.lock().unwrap(), 3);
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
    // The edge is intact, so the current ledger still reads through it: `one` and the three
    // writes under the current id, `oldentry00` under the old one.
    assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 5);
}

/// One raw statement through the fixture's database, as the other machine's racing write.
fn raw(inner: &Arc<SqliteTransport>, sql: &str) {
    let body =
        json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
            .to_string();
    let response = inner
        .post("https://example.test", body.as_bytes(), &[])
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(value["results"][0]["type"], "ok", "{value}");
}

/// #33: a concurrent row in each table the snapshot reads -- every one but `project_aliases`
/// itself -- guards the first DELETE off, and the retry removes the edge. The lifecycle row is
/// deliberately undecodable: the guard counts raw rows, including the ones the snapshot's
/// decoding skips.
#[test]
fn alias_remove_notices_a_concurrent_row_in_every_snapshot_table() {
    use memory_store::AliasFrom;
    let fresh: cort::memory::MemoryEntry = serde_json::from_value(
        json!({"id":"fresh0000000001","key":"fresh","claim":"B","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"}),
    )
    .unwrap();
    let quote = |body: String| body.replace('\'', "''");
    let cases: [(&str, String); 7] = [
        (
            "project_memory",
            quote(serde_json::to_string(&fresh).unwrap()),
        ),
        (
            "project_questions",
            quote(r#"{"id":"qq00000000001","kind":"unknown","recorded_at":"1"}"#.into()),
        ),
        (
            "project_reminders",
            quote(r#"{"id":"rr00000000001","kind":"unknown","recorded_at":"1"}"#.into()),
        ),
        (
            "project_handoffs",
            quote(r#"{"id":"hh00000000001","kind":"unknown","recorded_at":"1"}"#.into()),
        ),
        (
            "project_roles",
            quote(r#"{"id":"ro00000000001","kind":"unknown","recorded_at":"1"}"#.into()),
        ),
        (
            "project_wake_checks",
            quote(r#"{"id":"ww00000000001","kind":"unknown","recorded_at":"1"}"#.into()),
        ),
        // Undecodable on purpose: the snapshot skips it, the guard's raw count does not.
        ("project_memory_lifecycle", "{not json".into()),
    ];
    for (table, body) in cases {
        let f = Fixture::new();
        let current = f.project();
        f.record("one", "A", None).unwrap();
        f.insert("old", &old_entry("oldentry00", "other"));
        f.alias("old", &current);
        let sql = format!("INSERT INTO {table} VALUES ('{current}', 'fresh0000000001', '{body}')");
        let inner = f.inner.clone();
        let (racing, deletes) = racing_ledger(
            &f.inner,
            Box::new(move |nth| {
                if nth == 1 {
                    raw(&inner, &sql);
                }
            }),
        );
        let removed =
            memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &racing)
                .unwrap_or_else(|error| panic!("{table}: {error:?}"));
        assert_eq!(removed.outcome, "removed", "{table}");
        // The guard refused the first DELETE; only the retry's landed.
        assert_eq!(
            *deletes.lock().unwrap(),
            2,
            "{table}: one guarded attempt, one landing"
        );
        assert!(
            memory_store::alias_list_with(f.root(), &f.ledger)
                .unwrap()
                .aliases
                .is_empty(),
            "{table}"
        );
    }
}

/// #33 r2, defect 1: equal counts can hide a changed component. Chain B-A-C, B holds E1, C
/// one unrelated entry; after the snapshot for removing B-A, another machine removes B-C,
/// links A to the empty D and records E2 under A superseding E1. Every count still matches --
/// C's entry left the component as E2 entered it, B-C left as A-D entered -- so the count
/// guard alone unlinks and leaves E2 pointing at an id out of reach. The DELETE must also
/// require that the component's other alias edges are exactly the snapshot's.
#[test]
fn alias_remove_changed_edges_behind_equal_counts_are_refused() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    // A plain read provisions the schema; the rows below are seeded raw.
    f.ledger.read(&current).unwrap();
    f.insert("B", &old_entry("oldentry00", "choice"));
    f.insert("C", &old_entry("unrelated1", "other"));
    f.alias("B", &current);
    f.alias("B", "C");
    assert_eq!(f.ledger.read(&current).unwrap().entries.len(), 2);
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let linked = current.clone();
    let (racing, deletes) = racing_ledger(
        &f.inner,
        Box::new(move |nth| {
            if nth > 1 {
                return;
            }
            raw(
                &inner,
                "DELETE FROM project_aliases WHERE old_project = 'B' AND new_project = 'C'",
            );
            raw(
                &inner,
                &format!("INSERT INTO project_aliases VALUES ('{linked}', 'D', 'now', 'test')"),
            );
            // E2 under the current project, superseding E1, through the real record path.
            let second = Ledger::with_transport(
                "https://example.test",
                "test",
                Box::new(Plain(inner.clone())),
            )
            .unwrap();
            memory_store::record_with(
                &root,
                "choice",
                "new",
                Path::new("decision.md"),
                1,
                Some("oldentry00"),
                &second,
            )
            .unwrap();
        }),
    );
    let refused =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("B".into()), &racing);
    // With the edge intact E2's supersession still resolves through it.
    let read = f.ledger.read(&current).expect("the ledger must still read");
    assert_eq!(read.entries.len(), 2);
    let message = match refused {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(message.starts_with("alias_in_use"), "{message}");
    assert!(message.contains("oldentry00"), "{message}");
    assert_eq!(*deletes.lock().unwrap(), 1);
}

/// #33 r2, defect 2: a lost reply after a DELETE that matched nothing -- the follow-up read
/// finds the pair still linked -- must let the bounded retry check again, not answer
/// `NotRecorded` at once.
#[test]
fn alias_remove_lost_reply_with_edge_still_linked_retries() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias("old", &current);
    // A fresh valid row under the current project trips the guard, so the forwarded DELETE
    // matches nothing; its reply is then lost as a timeout would lose it.
    let fresh: cort::memory::MemoryEntry = serde_json::from_value(
        json!({"id":"fresh0000000002","key":"fresh","claim":"B","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"}),
    )
    .unwrap();
    let race = format!(
        "INSERT INTO project_memory VALUES ('{current}', 'fresh0000000002', '{}')",
        serde_json::to_string(&fresh).unwrap().replace('\'', "''")
    );
    let inner = f.inner.clone();
    let lost = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(LostReply {
            inner: inner.clone(),
            write: Arc::new(Mutex::new(Box::new(move |_| raw(&inner, &race)))),
            hijacked: Mutex::new(false),
        }),
    )
    .unwrap();
    let removed =
        memory_store::alias_remove_with(f.root(), AliasFrom::Project("old".into()), &lost).unwrap();
    assert_eq!(removed.outcome, "removed");
    assert!(memory_store::alias_list_with(f.root(), &f.ledger)
        .unwrap()
        .aliases
        .is_empty());
    let entries = f.ledger.read(&current).unwrap().entries;
    assert_eq!(entries.len(), 2);
}

/// #33 r2, defect 3: a positive count that differs from the snapshot's means the statement
/// deleted something, so a follow-up read that fails leaves the outcome unknown; only a zero
/// count with a failed follow-up read stays `NotRecorded`.
#[test]
fn alias_remove_positive_mismatch_with_failed_pair_read_is_unknown() {
    use memory_store::AliasFrom;
    // One direction of the two the snapshot saw is removed concurrently, so the DELETE
    // deletes the other and reports 1 of 2; the pair read then fails.
    let f = Fixture::new();
    let current = f.project();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias("old", &current);
    f.alias(&current, "old");
    f.arm(
        2,
        Action::Sql(format!(
            "DELETE FROM project_aliases WHERE old_project = '{current}' AND new_project = 'old'"
        )),
    );
    f.arm(3, Action::Fail(503));
    let refused = match memory_store::alias_remove_with(
        f.root(),
        AliasFrom::Project("old".into()),
        &f.ledger,
    ) {
        Err(error) => error,
        Ok(outcome) => panic!("expected OutcomeUnknown, got Ok({outcome:?})"),
    };
    assert!(
        matches!(refused, LedgerError::OutcomeUnknown { .. }),
        "a positive mismatch with a failed pair read is an unknown outcome, got {refused:?}"
    );
    // Zero deleted -- the guard refused a concurrent write -- with the pair read failing:
    // nothing this statement did can be half-known, so this stays NotRecorded.
    let g = Fixture::new();
    let current = g.project();
    g.record("one", "A", None).unwrap();
    g.insert("old", &old_entry("oldentry01", "other"));
    g.alias("old", &current);
    let fresh: cort::memory::MemoryEntry = serde_json::from_value(
        json!({"id":"fresh0000000003","key":"fresh","claim":"B","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"}),
    )
    .unwrap();
    g.arm(
        2,
        Action::Sql(format!(
            "INSERT INTO project_memory VALUES ('{current}', 'fresh0000000003', '{}')",
            serde_json::to_string(&fresh).unwrap().replace('\'', "''")
        )),
    );
    g.arm(3, Action::Fail(503));
    let refused = match memory_store::alias_remove_with(
        g.root(),
        AliasFrom::Project("old".into()),
        &g.ledger,
    ) {
        Err(error) => error,
        Ok(outcome) => panic!("expected NotRecorded, got Ok({outcome:?})"),
    };
    assert!(
        matches!(refused, LedgerError::NotRecorded { .. }),
        "a zero count with a failed pair read stays not recorded, got {refused:?}"
    );
}

#[test]
fn supersedes_across_alias_requires_link() {
    let f = Fixture::new();
    let a = f.project();
    let entry = f.record("choice", "old", None).unwrap();
    f.insert("B", &entry);
    f.sql(&format!("DELETE FROM project_memory WHERE project = '{a}'"));
    assert!(matches!(
        f.record("choice", "new", Some(&entry.id)),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    f.alias(&a, "B");
    let updated = f.record("choice", "new", Some(&entry.id[..8])).unwrap();
    assert_eq!(updated.supersedes.as_deref(), Some(entry.id.as_str()));
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!((status.total_entries, status.active_entries), (2, 1));
}

#[test]
fn resolve_component_conflict_counts_distinct_ids() {
    let f = Fixture::new();
    let a = f.project();
    let x = f.record("choice", "X", None).unwrap();
    f.insert("B", &x);
    let mut y = x.clone();
    y.id = "other-id".into();
    y.claim = "Y".into();
    f.sql("DROP INDEX project_memory_chain");
    f.insert("B", &y);
    f.alias(&a, "B");
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!((status.total_entries, status.active_entries), (2, 2));
    assert_eq!(status.conflicts.len(), 1);
    assert!(status.conflicts[0].active_ids.contains(&x.id));
    assert!(status.conflicts[0].active_ids.contains(&y.id));
    memory_store::resolve_with(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        2,
        &[x.id, y.id],
        &f.ledger,
    )
    .unwrap();
    let status = memory_store::status_with(f.root(), &f.ledger, "test").unwrap();
    assert_eq!((status.total_entries, status.active_entries), (3, 1));
    assert!(status.conflicts.is_empty());
}

#[test]
fn duplicate_claims_merge_and_collisions_fail() {
    let f = Fixture::new();
    let a = f.project();
    let entry = f.record("choice", "X", None).unwrap();
    f.insert("B", &entry);
    f.alias(&a, "B");
    assert_eq!(f.ledger.read(&a).unwrap().entries.len(), 1);
    f.sql("DELETE FROM project_memory WHERE project = 'B'");
    let mut unstamped = entry.clone();
    unstamped.recorded_machine = None;
    unstamped.recorded_machine_source = None;
    f.insert("B", &unstamped);
    let merged = f.ledger.read(&a).unwrap();
    assert_eq!(merged.entries.len(), 1);
    assert_eq!(merged.entries[0].recorded_machine, entry.recorded_machine);
    f.sql("DELETE FROM project_memory WHERE project = 'B'");
    unstamped.claim = "different".into();
    f.insert("B", &unstamped);
    assert!(
        matches!(f.ledger.read(&a), Err(LedgerError::Message(message)) if message.contains("collision"))
    );
}

#[test]
fn pre_read_and_definite_write_failures_save_no_row() {
    let f = Fixture::new();
    f.arm(1, Action::Fail(503));
    assert!(matches!(
        f.record("one", "A", None),
        Err(LedgerError::NotRecorded { .. })
    ));
    // The failed read above left the database empty; provision it so post 2 below is the INSERT.
    f.ledger.read(&f.project()).unwrap();
    // 401 is a definite refusal, not an unknown outcome: no reread follows the failed write.
    let before = f.control.lock().unwrap().posts;
    f.arm(2, Action::Fail(401));
    assert!(matches!(
        f.record("two", "B", None),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Unauthorized
        })
    ));
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn timeout_after_forward_is_reconciled() {
    let f = Fixture::new();
    // Provision first: the first read of an empty database is three posts, not one.
    f.ledger.read(&f.project()).unwrap();
    f.arm(2, Action::ForwardThenTimeout);
    assert!(f.record("choice", "A", None).is_ok());
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
}

#[test]
fn timeout_after_forward_and_failed_reread_is_unknown() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::Fail(503));
    let result = f.record("choice", "A", None);
    let Err(LedgerError::OutcomeUnknown {
        id,
        key: Some(key),
        kind,
    }) = result
    else {
        panic!("expected outcome unknown: {result:?}");
    };
    assert_eq!(key, "choice");
    assert_eq!(kind, cort::remote::ErrorKind::Timeout);
    assert!(f
        .ledger
        .read(&f.project())
        .unwrap()
        .entries
        .iter()
        .any(|entry| entry.id == id));
}

#[test]
fn committed_write_with_failed_reread_keeps_row() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    f.arm(3, Action::Fail(503));
    let result = f.record("choice", "A", None);
    let Err(LedgerError::CommittedUnverified { id, .. }) = result else {
        panic!("expected committed unverified: {result:?}");
    };
    assert!(f
        .ledger
        .read(&f.project())
        .unwrap()
        .entries
        .iter()
        .any(|entry| entry.id == id));
}

#[test]
fn unforwarded_timeout_with_good_reread_is_not_recorded() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    f.arm(2, Action::Fail(504));
    assert!(matches!(
        f.record("choice", "A", None),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Timeout
        })
    ));
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn timeout_reread_ignores_an_id_visible_only_through_an_alias() {
    let f = Fixture::new();
    let project = f.project();
    // The first read creates the alias table.
    f.ledger.read(&project).unwrap();
    f.alias(&project, "renamed");
    f.arm(2, Action::ForwardThenTimeout);
    // Before the reread, move the committed row to the aliased project: the merged ledger
    // still shows the id, but nothing is stored under this project.
    f.arm(
        3,
        Action::Sql(format!(
            "UPDATE project_memory SET project = 'renamed' WHERE project = '{project}'"
        )),
    );
    assert!(matches!(
        f.record("choice", "A", None),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Timeout
        })
    ));
}

#[test]
fn superseded_row_deleted_before_write_is_missing() {
    let f = Fixture::new();
    let first = f.record("choice", "A", None).unwrap();
    f.arm(
        2,
        Action::Sql(format!(
            "DELETE FROM project_memory WHERE id = '{}'",
            first.id
        )),
    );
    assert!(matches!(
        f.record("choice", "B", Some(&first.id)),
        Err(LedgerError::SupersedesMissing { .. })
    ));
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn competing_active_entry_is_rejected() {
    let f = Fixture::new();
    // Seed another key so the SQL can copy this project's id without a hard-coded hash.
    f.record("seed", "seed", None).unwrap();
    f.arm(2, Action::Sql(competing_sql("competing")));
    let result = f.record("choice", "A", None);
    assert_eq!(
        result.unwrap_err(),
        LedgerError::ChainTaken {
            key: "choice".into(),
            existing_id: "competing".into(),
            resolution: false,
        }
    );
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 2);
}

#[test]
fn chain_taken_lookup_failure_is_not_recorded() {
    for (status, kind) in [
        (401, cort::remote::ErrorKind::Unauthorized),
        (504, cort::remote::ErrorKind::Timeout),
        (400, cort::remote::ErrorKind::Sql),
    ] {
        let f = Fixture::new();
        f.record("seed", "seed", None).unwrap();
        f.arm(2, Action::Sql(competing_sql("competing")));
        f.arm(3, Action::Fail(status));
        assert_eq!(
            f.record("choice", "A", None).unwrap_err(),
            LedgerError::NotRecorded { kind }
        );
        let after = f.ledger.read(&f.project()).unwrap();
        assert_eq!(after.entries.len(), 2);
        assert!(after.entries.iter().all(|entry| entry.claim != "A"));
    }
    let f = Fixture::new();
    let first = f.record("choice", "A", None).unwrap();
    f.arm(
        2,
        Action::Sql(format!(
            "DELETE FROM project_memory WHERE id = '{}'",
            first.id
        )),
    );
    f.arm(3, Action::Fail(504));
    assert_eq!(
        f.record("choice", "B", Some(&first.id)).unwrap_err(),
        LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Timeout
        }
    );
    assert!(f.ledger.read(&f.project()).unwrap().entries.is_empty());
}

#[test]
fn resolve_missing_predecessor_and_new_conflict() {
    let f = Fixture::new();
    f.record("seed", "seed", None).unwrap();
    f.seed_legacy_duplicate();
    f.arm(2, Action::Sql(competing_sql("competing")));
    let Err(LedgerError::Conflict { id, .. }) = f.record("choice", "A", None) else {
        panic!("expected conflict");
    };
    let ids = vec![id, "competing".into()];
    f.arm(
        2,
        Action::Sql("DELETE FROM project_memory WHERE id = 'competing'".into()),
    );
    let result = memory_store::resolve_with(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        2,
        &ids,
        &f.ledger,
    );
    assert!(matches!(result, Err(LedgerError::SupersedesMissing { .. })));
    // Put the missing row back, then insert a third active claim immediately before resolution.
    f.arm(1, Action::Sql(competing_sql("competing")));
    f.ledger.read(&f.project()).unwrap();
    f.arm(2, Action::Sql(competing_sql("third")));
    let result = memory_store::resolve_with(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        2,
        &ids,
        &f.ledger,
    );
    let Err(LedgerError::Conflict { id, active_ids, .. }) = result else {
        panic!("expected conflict: {result:?}");
    };
    assert!(active_ids.contains(&id));
    assert!(active_ids.contains(&"third".to_string()));
    assert!(f
        .ledger
        .read(&f.project())
        .unwrap()
        .entries
        .iter()
        .any(|entry| entry.id == id));
}

#[test]
fn resolve_settles_two_active_entries() {
    let f = Fixture::new();
    f.record("seed", "seed", None).unwrap();
    f.seed_legacy_duplicate();
    f.arm(2, Action::Sql(competing_sql("competing")));
    let Err(LedgerError::Conflict { id, .. }) = f.record("choice", "A", None) else {
        panic!("expected conflict");
    };
    let resolved = memory_store::resolve_with(
        f.root(),
        "choice",
        "resolved",
        Path::new("decision.md"),
        2,
        &[id.clone(), "competing".into()],
        &f.ledger,
    )
    .unwrap();
    let after = f.ledger.read(&f.project()).unwrap();
    let replaced = |id: &str| {
        after.entries.iter().any(|other| {
            other.supersedes.as_deref() == Some(id) || other.resolves.iter().any(|r| r == id)
        })
    };
    let active: Vec<_> = after
        .entries
        .iter()
        .filter(|entry| entry.key == "choice" && !replaced(&entry.id))
        .collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, resolved.id);
    let mut expected = vec![id, "competing".to_string()];
    expected.sort();
    assert_eq!(resolved.resolves, expected);
}

/// A 400 classifies as `Sql`, which a malformed response to a committed write also produces, so
/// it is settled by the reread instead of being reported as not recorded.
#[test]
fn sql_error_after_a_committed_write_is_settled_by_the_reread() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    f.arm(2, Action::ForwardThenFail(400));
    assert!(f.record("choice", "A", None).is_ok());
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
    f.arm(2, Action::Fail(400));
    let result = f.record("other", "B", None);
    assert!(
        matches!(
            result,
            Err(LedgerError::NotRecorded {
                kind: cort::remote::ErrorKind::Sql
            })
        ),
        "{result:?}"
    );
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
}

/// A resolution's slot is its set of ids, not the order the caller typed them in: a competing
/// resolution of the same entries landed first, so this one is refused, and as a resolution.
#[test]
fn resolution_slot_ignores_the_order_ids_were_given() {
    let f = Fixture::new();
    let a = f.project();
    let x = f.record("choice", "X", None).unwrap();
    let mut y = x.clone();
    y.id = "f0".repeat(32);
    y.claim = "Y".into();
    // Another project id keeps the second root out of this project's chain slot.
    f.insert("B", &y);
    f.alias(&a, "B");
    let mut sorted = vec![x.id.clone(), y.id.clone()];
    sorted.sort();
    let winner = json!({"id":"winner","key":"choice","claim":"won","source":"decision.md",
        "source_line":1,"source_sha256":"hash","recorded_at":"1","resolves":sorted})
    .to_string()
    .replace('\'', "''");
    f.arm(
        2,
        Action::Sql(format!(
            "INSERT INTO project_memory VALUES ('{a}', 'winner', '{winner}')"
        )),
    );
    let reversed: Vec<String> = sorted.iter().rev().cloned().collect();
    let result = memory_store::resolve_with(
        f.root(),
        "choice",
        "lost",
        Path::new("decision.md"),
        2,
        &reversed,
        &f.ledger,
    );
    assert_eq!(
        result.unwrap_err(),
        LedgerError::ChainTaken {
            key: "choice".into(),
            existing_id: "winner".into(),
            resolution: true,
        }
    );
}

/// An ignored insert whose cause cannot be looked up wrote nothing, but is not a missing
/// predecessor either.
#[test]
fn ignored_insert_with_failed_lookup_is_not_recorded() {
    let f = Fixture::new();
    let first = f.record("choice", "A", None).unwrap();
    let rival = json!({"id":"rival","key":"choice","claim":"other","source":"decision.md",
        "source_line":1,"source_sha256":"hash","recorded_at":"1","supersedes":first.id})
    .to_string()
    .replace('\'', "''");
    f.arm(
        2,
        Action::Sql(format!(
            "INSERT INTO project_memory VALUES ('{}', 'rival', '{rival}')",
            f.project()
        )),
    );
    f.arm(3, Action::Fail(504));
    assert_eq!(
        f.record("choice", "B", Some(&first.id)).unwrap_err(),
        LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Timeout
        }
    );
}

/// Records every request body, so a test can see exactly what one read sent.
struct Recording {
    inner: Arc<SqliteTransport>,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl Transport for Recording {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.bodies
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(body).into_owned());
        self.inner.post(url, body, headers)
    }
}

fn recording_ledger() -> (Ledger, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Recording {
            inner: Arc::new(SqliteTransport::new().unwrap()),
            bodies: bodies.clone(),
        }),
    )
    .unwrap();
    (ledger, bodies)
}

#[test]
fn read_with_lifecycle_one_round_trip() {
    let (ledger, bodies) = recording_ledger();
    // The tables are created when a read first finds one missing; that read is not the subject.
    ledger.read("p").unwrap();
    bodies.lock().unwrap().clear();
    let (read, rows) = ledger.read_with_lifecycle("p").unwrap();
    assert!(read.entries.is_empty());
    assert!(rows.events.is_empty());
    assert_eq!(rows.unreadable, 0);
    {
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1, "one pipeline, got {bodies:?}");
        let sent = &bodies[0];
        assert!(!sent.contains("CREATE"), "{sent}");
        for needle in [
            "SELECT project, body FROM project_memory WHERE project IN (WITH RECURSIVE",
            "SELECT body FROM project_memory_lifecycle WHERE project IN (WITH RECURSIVE",
        ] {
            assert!(sent.contains(needle), "{needle} missing from {sent}");
        }
    }
    // The plain read does not select from the lifecycle table.
    bodies.lock().unwrap().clear();
    ledger.read("p").unwrap();
    let plain_bodies = bodies.lock().unwrap();
    assert_eq!(plain_bodies.len(), 1);
    assert!(!plain_bodies[0].contains("SELECT body FROM project_memory_lifecycle"));
}

#[test]
fn read_with_lifecycle_counts_bad_rows() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    let project = f.project();
    let good = json!({"id":"e1","kind":"on","recorded_at":"5"}).to_string();
    for (id, body) in [
        ("e1", good.as_str()),
        ("bad-json", "{not json"),
        (
            "no-entry",
            r#"{"id":"e2","kind":"archive","recorded_at":"6"}"#,
        ),
    ] {
        f.sql(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{project}', '{id}', '{}')",
            body.replace('\'', "''")
        ));
    }
    // (A non-text cell also counts as unreadable in `read_with_lifecycle`; the fake transport
    // cannot carry a blob or a multi-statement injected cell, so only the decode path is run.)
    let (read, rows) = f.ledger.read_with_lifecycle(&project).unwrap();
    assert!(read.entries.is_empty());
    assert_eq!(rows.events.len(), 1);
    assert_eq!(rows.events[0].id, "e1");
    assert_eq!(rows.unreadable, 2);
}

fn lifecycle_row(f: &Fixture, project: &str, event: &serde_json::Value) {
    f.sql(&format!(
        "INSERT INTO project_memory_lifecycle VALUES ('{project}', '{}', '{}')",
        event["id"].as_str().unwrap(),
        event.to_string().replace('\'', "''")
    ));
}

#[test]
fn alias_remove_refuses_when_lifecycle_rows_cross() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let current = f.project();
    f.record("one", "A", None).unwrap();
    let old_entry: cort::memory::MemoryEntry = serde_json::from_value(json!({"id":"oldentry00","key":"other","claim":"B","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"})).unwrap();
    f.insert("old", &old_entry);
    f.alias(&current, "old");
    // The event lives under the current id while the entry it acts on lives under the old one.
    lifecycle_row(
        &f,
        &current,
        &json!({"id":"ev000001","kind":"archive","entry":"oldentry00","recorded_at":"9"}),
    );
    let refused = match memory_store::alias_remove_with(
        f.root(),
        AliasFrom::Project("old".into()),
        &f.ledger,
    ) {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(refused.starts_with("alias_in_use"), "{refused}");
    assert!(refused.contains("oldentry00"), "{refused}");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        1
    );
    // An event naming an id no component holds is an orphan and blocks nothing.
    let g = Fixture::new();
    let current = g.project();
    g.record("one", "A", None).unwrap();
    g.insert("old", &old_entry);
    g.alias(&current, "old");
    lifecycle_row(
        &g,
        &current,
        &json!({"id":"ev000002","kind":"archive","entry":"nobodyholds","recorded_at":"9"}),
    );
    assert_eq!(
        memory_store::alias_remove_with(g.root(), AliasFrom::Project("old".into()), &g.ledger)
            .unwrap()
            .outcome,
        "removed"
    );
}

#[test]
fn alias_add_accepts_old_id_with_only_lifecycle_rows() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    lifecycle_row(
        &f,
        "old-lifecycle-only",
        &json!({"id":"ev000003","kind":"on","recorded_at":"3"}),
    );
    let linked = memory_store::alias_add_with(
        f.root(),
        AliasFrom::Project("old-lifecycle-only".into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(linked.outcome, "linked");
    let empty = Fixture::new();
    assert!(matches!(
        memory_store::alias_add_with(empty.root(), AliasFrom::Project("nothing".into()), &empty.ledger),
        Err(LedgerError::Message(message)) if message.contains("URL may be wrong")
    ));
}

fn old_entry(id: &str, key: &str) -> cort::memory::MemoryEntry {
    serde_json::from_value(json!({"id":id,"key":key,"claim":"B","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"})).unwrap()
}

fn remove_old(f: &Fixture) -> Result<memory_store::AliasOutcome, LedgerError> {
    memory_store::alias_remove_with(
        f.root(),
        memory_store::AliasFrom::Project("old".into()),
        &f.ledger,
    )
}

#[test]
fn alias_remove_lifecycle_event_and_entry_in_same_component_is_removed() {
    let f = Fixture::new();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias(&f.project(), "old");
    // Both sit under `old`: after the removal they still share a component.
    lifecycle_row(
        &f,
        "old",
        &json!({"id":"ev000010","kind":"archive","entry":"oldentry00","recorded_at":"9"}),
    );
    assert_eq!(remove_old(&f).unwrap().outcome, "removed");
}

#[test]
fn alias_remove_lifecycle_event_under_old_naming_current_entry_is_refused() {
    let f = Fixture::new();
    let one = f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias(&f.project(), "old");
    lifecycle_row(
        &f,
        "old",
        &json!({"id":"ev000011","kind":"archive","entry":one.id,"recorded_at":"9"}),
    );
    let refused = match remove_old(&f) {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(refused.starts_with("alias_in_use"), "{refused}");
    assert!(refused.contains(&one.id), "{refused}");
}

#[test]
fn alias_remove_crossing_superseded_by_alone_is_refused() {
    let f = Fixture::new();
    let one = f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias(&f.project(), "old");
    // `entry` stays in the current component; only `superseded_by` crosses.
    lifecycle_row(
        &f,
        &f.project(),
        &json!({"id":"ev000012","kind":"archive","entry":one.id,"superseded_by":"oldentry00","recorded_at":"9"}),
    );
    let refused = match remove_old(&f) {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(refused.starts_with("alias_in_use"), "{refused}");
    assert!(refused.contains("oldentry00"), "{refused}");
    assert!(!refused.contains(&one.id), "{refused}");
}

#[test]
fn alias_remove_crossing_parent_alone_is_refused() {
    // 2b t1 (a24): `entry` stays in the current component; only the declared `parent`
    // crosses, and removing the alias would separate the entry from its parent.
    let f = Fixture::new();
    let one = f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    f.alias(&f.project(), "old");
    lifecycle_row(
        &f,
        &f.project(),
        &json!({"id":"ev000013","kind":"parent","entry":one.id,"parent":"oldentry00","recorded_at":"9"}),
    );
    let refused = match remove_old(&f) {
        Err(LedgerError::Message(message)) => message,
        other => panic!("expected alias_in_use, got {other:?}"),
    };
    assert!(refused.starts_with("alias_in_use"), "{refused}");
    assert!(refused.contains("oldentry00"), "{refused}");
    assert!(!refused.contains(&one.id), "{refused}");
    // With no parent event the same split is unremarkable, as today.
    let g = Fixture::new();
    g.record("one", "A", None).unwrap();
    g.insert("old", &old_entry("oldentry00", "other"));
    g.alias(&g.project(), "old");
    assert_eq!(remove_old(&g).unwrap().outcome, "removed");
}

#[test]
fn undecodable_lifecycle_row_blocks_neither_alias_add_nor_remove() {
    let f = Fixture::new();
    f.record("one", "A", None).unwrap();
    f.insert("old", &old_entry("oldentry00", "other"));
    for project in [f.project(), "old".to_string()] {
        f.sql(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{project}', 'bad-{project}', '{{not json')"
        ));
    }
    let linked = memory_store::alias_add_with(
        f.root(),
        memory_store::AliasFrom::Project("old".into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(linked.outcome, "linked");
    assert_eq!(remove_old(&f).unwrap().outcome, "removed");
}

/// A ledger whose every request body is kept, over a database the test can also reach raw.
struct Recorded {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl Recorded {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init"],
            vec!["remote", "add", "origin", "https://example.test/lazy.git"],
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
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Recording {
                inner: inner.clone(),
                bodies: bodies.clone(),
            }),
        )
        .unwrap();
        Self {
            _temp: temp,
            ledger,
            inner,
            bodies,
        }
    }
    fn root(&self) -> &Path {
        self._temp.path()
    }
    fn raw(&self, sql: &str) -> Vec<serde_json::Value> {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
        value["results"][0]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
    fn tables(&self) -> Vec<String> {
        self.raw("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'project_%' ORDER BY name")
            .iter()
            .map(|row| row[0]["value"].as_str().unwrap().to_string())
            .collect()
    }
}

const ALL_TABLES: [&str; 9] = [
    "project_aliases",
    "project_handoffs",
    "project_memory",
    "project_memory_lifecycle",
    "project_memory_use",
    "project_questions",
    "project_reminders",
    "project_roles",
    "project_wake_checks",
];

/// Every read command that used to carry the `CREATE` prefix, by name.
type ReadCommand = (&'static str, fn(&Recorded));

fn read_commands() -> Vec<ReadCommand> {
    fn question_list(f: &Recorded) {
        cort::question_store::list_with(
            f.root(),
            cort::question_store::ListFilter::All,
            None,
            None,
            &f.ledger,
        )
        .unwrap();
    }
    fn remind_list(f: &Recorded) {
        cort::remind_store::list_with(
            f.root(),
            cort::remind_store::ListFilter::All,
            None,
            None,
            &f.ledger,
        )
        .unwrap();
    }
    fn role_who(f: &Recorded) {
        cort::role_store::who_with(f.root(), &f.ledger).unwrap();
    }
    fn handoff_list(f: &Recorded) {
        cort::handoff_store::list_with(f.root(), None, true, &f.ledger).unwrap();
    }
    vec![
        ("read", |f| {
            let project = memory_store::project(f.root()).unwrap();
            assert!(f.ledger.read(&project).unwrap().entries.is_empty());
        }),
        ("read_with_lifecycle", |f| {
            let project = memory_store::project(f.root()).unwrap();
            f.ledger.read_with_lifecycle(&project).unwrap();
        }),
        ("search recall", |f| {
            memory_store::recall_all_with(f.root(), "anything", &f.ledger, false).unwrap();
        }),
        ("alias list", |f| {
            assert!(memory_store::alias_list_with(f.root(), &f.ledger).is_ok());
        }),
        ("question list", question_list),
        ("remind list", remind_list),
        ("role who", role_who),
        ("handoff list", handoff_list),
    ]
}

fn assert_no_create(f: &Recorded, what: &str) {
    for body in f.bodies.lock().unwrap().iter() {
        assert!(!body.contains("CREATE"), "{what} sent a CREATE: {body}");
    }
}

#[test]
fn reads_on_provisioned_tables_send_no_create() {
    let f = Recorded::new();
    // One pass provisions everything; the passes after it must not send a CREATE.
    for (_, run) in read_commands() {
        run(&f);
    }
    assert_eq!(f.tables(), ALL_TABLES);
    f.bodies.lock().unwrap().clear();
    for (name, run) in read_commands() {
        run(&f);
        assert_no_create(&f, name);
    }
    assert!(!f.bodies.lock().unwrap().is_empty());
}

#[test]
fn every_read_answers_empty_on_a_brand_new_database_and_leaves_all_tables() {
    for (name, run) in read_commands() {
        let f = Recorded::new();
        assert!(f.tables().is_empty());
        run(&f);
        assert_eq!(f.tables(), ALL_TABLES, "{name} left the schema incomplete");
    }
}

#[test]
fn a_read_that_meets_one_missing_table_creates_the_rest_too() {
    let f = Recorded::new();
    f.ledger.read("p").unwrap();
    // `read` never touches the aliases or reminders table by name beyond the component query;
    // dropping reminders and aliases proves the whole schema is recreated, not just the miss.
    f.raw("DROP TABLE project_aliases");
    f.raw("DROP TABLE project_reminders");
    assert!(!f.tables().contains(&"project_reminders".to_string()));
    f.ledger.read("p").unwrap();
    assert_eq!(f.tables(), ALL_TABLES);
}

/// Each write below drops its own table AFTER the command's read and BEFORE its INSERT (armed
/// at post 2: post 1 is the read), so the INSERT is the statement that meets the missing table
/// and only `execute_provisioned` can save it.
fn provisioned_fixture() -> Fixture {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    f
}

#[test]
fn record_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    f.arm(2, Action::Sql("DROP TABLE project_memory".into()));
    f.record("choice", "A", None).unwrap();
    assert_eq!(f.ledger.read(&f.project()).unwrap().entries.len(), 1);
}

#[test]
fn alias_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old-project", &row);
    f.arm(2, Action::Sql("DROP TABLE project_aliases".into()));
    let out = memory_store::alias_add_with(
        f.root(),
        memory_store::AliasFrom::Project("old-project".into()),
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out.outcome, "linked");
    let aliases = memory_store::alias_list_with(f.root(), &f.ledger)
        .unwrap()
        .aliases;
    assert_eq!(aliases.len(), 1);
}

#[test]
fn lifecycle_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    f.arm(2, Action::Sql("DROP TABLE project_memory_lifecycle".into()));
    cort::lifecycle_store::switch_with(f.root(), &f.ledger, true, None).unwrap();
    let (_, rows) = f.ledger.read_with_lifecycle(&f.project()).unwrap();
    assert_eq!(rows.events.len(), 1);
}

#[test]
fn question_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    f.arm(2, Action::Sql("DROP TABLE project_questions".into()));
    cort::question_store::add_with(
        f.root(),
        cort::question_store::AddArgs {
            text: "which one".into(),
            options: Vec::new(),
            recommend: None,
            blocks: None,
            by: None,
            harness: None,
            force: false,
        },
        &f.ledger,
    )
    .unwrap();
    let listed = cort::question_store::list_with(
        f.root(),
        cort::question_store::ListFilter::All,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(listed["questions"].as_array().unwrap().len(), 1, "{listed}");
}

#[test]
fn reminder_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    f.arm(2, Action::Sql("DROP TABLE project_reminders".into()));
    cort::remind_store::add_with(
        f.root(),
        cort::remind_store::AddArgs {
            text: "later".into(),
            on: "2099-01-01+08:00".into(),
            lead: Some(1),
            blocks: None,
            harness: None,
            force: false,
            supersedes: None,
            wake: None,
            dry_run: false,
        },
        &f.ledger,
    )
    .unwrap();
    let listed = cort::remind_store::list_with(
        f.root(),
        cort::remind_store::ListFilter::All,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(listed["reminders"].as_array().unwrap().len(), 1, "{listed}");
}

#[test]
fn handoff_insert_survives_its_table_dropped_after_the_read() {
    let f = provisioned_fixture();
    f.arm(2, Action::Sql("DROP TABLE project_handoffs".into()));
    cort::handoff_store::snap_with(
        f.root(),
        cort::handoff_store::SnapArgs {
            role: "integrator".into(),
            session: "s1".into(),
            items: vec![cort::handoff::HandoffItem {
                text: "later".into(),
                probe: None,
                until: None,
                status: None,
                why: None,
                origin: None,
            }],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let listed = cort::handoff_store::list_with(f.root(), None, false, &f.ledger).unwrap();
    assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
}

#[test]
fn a_write_that_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    let before = f.control.lock().unwrap().posts;
    f.arm(2, Action::NeverSent);
    assert!(matches!(
        f.record("one", "A", None),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Unreachable
        })
    ));
    // The read before the write and the failed insert: nothing read the id back.
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
}

#[test]
fn a_write_that_may_have_been_sent_still_reads_back() {
    let f = Fixture::new();
    f.ledger.read(&f.project()).unwrap();
    let before = f.control.lock().unwrap().posts;
    f.arm(2, Action::Fail(503));
    assert!(matches!(
        f.record("one", "A", None),
        Err(LedgerError::NotRecorded { .. })
    ));
    // Read, failed insert, read-back.
    assert_eq!(f.control.lock().unwrap().posts, before + 3);
    // And when the read-back is lost too, the answer is unknown.
    f.arm(2, Action::Fail(503));
    f.arm(3, Action::Fail(503));
    assert!(matches!(
        f.record("two", "B", None),
        Err(LedgerError::OutcomeUnknown { .. })
    ));
}

#[test]
fn an_alias_write_that_never_left_is_not_recorded_with_no_read_back() {
    use memory_store::AliasFrom;
    let f = Fixture::new();
    let row = f.record("one", "A", None).unwrap();
    f.insert("old", &row);
    // Same offset as `alias_add_reports_unknown_and_remove_retries_a_lost_reply`: post 2 is the write.
    f.arm(2, Action::NeverSent);
    let before = f.control.lock().unwrap().posts;
    assert!(matches!(
        memory_store::alias_add_with(f.root(), AliasFrom::Project("old".into()), &f.ledger),
        Err(LedgerError::NotRecorded {
            kind: cort::remote::ErrorKind::Unreachable
        })
    ));
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
}

// ---------------------------------------------------------------------------------------------
// #20 t3: explicit recall merges globals (5/query, labelled), wake stays project-only, and
// full-term explicit hits emit `hit` use rows through the single memory_store writer (§6.5).
// ---------------------------------------------------------------------------------------------

fn record_global(
    f: &Fixture,
    key: &str,
    claim: &str,
) -> Result<cort::memory::MemoryEntry, LedgerError> {
    memory_store::record_optional_with_scope(
        f.root(),
        key,
        claim,
        None,
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Global,
    )
}

fn record_project(f: &Fixture, key: &str, claim: &str) -> cort::memory::MemoryEntry {
    memory_store::record_optional_with(f.root(), key, claim, None, &[], false, &f.ledger).unwrap()
}

/// The `project_memory_use` rows as `(project, entry, day, kind)` text tuples.
fn use_rows(f: &Fixture) -> Vec<(String, String, String, String)> {
    let body = json!({"requests":[{"type":"execute","stmt":{"sql":"SELECT project, entry, day, kind FROM project_memory_use ORDER BY project, entry","args":[]}},{"type":"close"}]})
        .to_string();
    let response = f
        .inner
        .post("https://example.test", body.as_bytes(), &[])
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(value["results"][0]["type"], "ok", "{value}");
    value["results"][0]["response"]["result"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|row| {
            let cell = |i: usize| row[i]["value"].as_str().unwrap_or_default().to_string();
            (cell(0), cell(1), cell(2), cell(3))
        })
        .collect()
}

fn counted(
    f: &Fixture,
    query: &str,
    also: &[String],
    keys: bool,
    all: bool,
) -> memory_store::RecallReport {
    memory_store::recall_report_counted_with(
        f.root(),
        &memory_store::RecallRequest {
            query,
            also,
            keys,
            include_hidden: all,
            tags: &[],
        },
        &f.ledger,
    )
    .unwrap()
}

#[test]
fn explicit_recall_merges_globals_labelled_after_project_hits() {
    // a3: same key active in both scopes shows both, project first, no conflict either side;
    // a query matching only a global leaves the project match describing the project side.
    let f = Fixture::new();
    let p = record_project(&f, "shared", "P alpha projalpha");
    let g = record_global(&f, "shared", "G alpha globalpha").unwrap();
    let recall = memory_store::recall_with(f.root(), "alpha", &f.ledger).unwrap();
    let ids: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
    assert_eq!(ids, [p.id.as_str(), g.id.as_str()]);
    assert!(recall.match_kind.is_none(), "project match is unchanged");
    assert_eq!(recall.global_match_kind.as_deref(), Some("all"));
    assert!(recall.global_omitted.is_none());
    assert!(recall.hits.iter().all(|h| h.evidence_status != "conflict"));
    let json = serde_json::to_value(&recall).unwrap();
    assert_eq!(json["hits"][1]["scope"], "global");
    assert_eq!(json["hits"][1]["origin_project"], f.project());
    assert!(json["hits"][0].get("scope").is_none());
    assert_eq!(json["global_match_kind"], "all");

    let only_global = memory_store::recall_with(f.root(), "globalpha", &f.ledger).unwrap();
    assert_eq!(only_global.hits.len(), 1);
    assert_eq!(only_global.hits[0].entry.id, g.id);
    assert!(
        only_global.match_kind.is_none(),
        "match still describes the project selection"
    );
    assert_eq!(only_global.global_match_kind.as_deref(), Some("all"));

    // a11 (foreign checkout): a sourced global hit still shows, labelled, never dropped.
    let sourced_global = memory_store::record_optional_with_scope(
        f.root(),
        "sourced-global",
        "sourced alpha glob",
        Some((Path::new("decision.md"), 1)),
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Global,
    )
    .unwrap();
    let recall = memory_store::recall_with(f.root(), "sourced", &f.ledger).unwrap();
    assert_eq!(recall.hits.len(), 1);
    assert_eq!(recall.hits[0].entry.id, sourced_global.id);
    assert_eq!(recall.hits[0].scope.as_deref(), Some("global"));
    assert!(recall.hits[0].origin_project.is_some());

    // a4: with no globals at all, and with globals that do not match, the merged answer is
    // byte-identical to the project-only whole-ledger answer.
    let plain = Fixture::new();
    record_project(&plain, "k", "alpha plain");
    let merged = serde_json::to_value(
        memory_store::recall_with(plain.root(), "alpha", &plain.ledger).unwrap(),
    )
    .unwrap();
    let whole = serde_json::to_value(
        memory_store::recall_whole_with(plain.root(), "alpha", &plain.ledger, false).unwrap(),
    )
    .unwrap();
    assert_eq!(merged, whole);
    record_global(&plain, "other", "unrelated words").unwrap();
    let merged = serde_json::to_value(
        memory_store::recall_with(plain.root(), "alpha", &plain.ledger).unwrap(),
    )
    .unwrap();
    assert_eq!(merged, whole, "a non-matching global changes nothing");
}

#[test]
fn global_cap_five_full_term_chooses_by_recency_and_displays_by_key() {
    // a5: 6 full-term globals -> 5 shown, chosen recorded_at desc (id desc on ties) and
    // displayed in key/id order after the project hits; global_omitted counts the rest.
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    let base = record_global(&f, "seed", "alpha seed").unwrap();
    for n in 1..=6usize {
        let mut e = base.clone();
        e.id = format!("cap{n:02}");
        e.key = format!("k{}", 7 - n);
        e.claim = "alpha cap".into();
        e.supersedes = None;
        e.resolves = vec![];
        e.recorded_at = format!("{}", n * 100);
        f.insert(&global, &e);
    }
    let recall = memory_store::recall_with(f.root(), "alpha cap", &f.ledger).unwrap();
    // Recency chooses n=6,5,4,3,2 (keys k1..k5); display is key order. The seed entry does
    // not match "alpha cap" (no "cap" term), so it is not part of the selection.
    let shown: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
    assert_eq!(shown, ["cap06", "cap05", "cap04", "cap03", "cap02"]);
    assert_eq!(recall.global_omitted, Some(1));
    assert_eq!(recall.global_match_kind.as_deref(), Some("all"));
    assert!(recall
        .hits
        .iter()
        .all(|h| h.scope.as_deref() == Some("global")));
}

#[test]
fn global_partial_fallback_keeps_partial_ranking_after_project_hits() {
    // a5 (partial half): partial globals keep select_terms' ranking (matched-count,
    // recorded_at desc, id asc) after the project hits, already capped at 5 there.
    let f = Fixture::new();
    let global = memory_store::global_project().to_string();
    record_project(&f, "proj", "alpha beta");
    let base = record_global(&f, "seed", "alpha beta").unwrap();
    for n in 1..=6usize {
        let mut e = base.clone();
        e.id = format!("par{n:02}");
        e.key = format!("p{n}");
        e.claim = "alpha beta".into();
        e.supersedes = None;
        e.resolves = vec![];
        e.recorded_at = format!("{}", n * 100);
        f.insert(&global, &e);
    }
    let recall = memory_store::recall_with(f.root(), "alpha beta gamma delta", &f.ledger).unwrap();
    assert_eq!(recall.match_kind.as_deref(), Some("partial"));
    assert_eq!(recall.global_match_kind.as_deref(), Some("partial"));
    assert!(recall.hits[0].scope.is_none(), "project partial first");
    let global_ids: Vec<_> = recall.hits[1..]
        .iter()
        .map(|h| h.entry.id.as_str())
        .collect();
    assert_eq!(global_ids, ["par06", "par05", "par04", "par03", "par02"]);
}

#[test]
fn wronged_global_is_absent_from_merged_recall_and_keys() {
    // a16-adjacent: a wrong-marked global leaves every merged surface at once; under --all
    // it shows labelled wrong in its own scope and earns no hit row.
    let f = Fixture::new();
    let g = record_global(&f, "badlesson", "alpha wronghere").unwrap();
    let global_scope = cort::lifecycle_store::Scope {
        project: None,
        global: true,
    };
    cort::lifecycle_store::switch_with_scope(f.root(), &f.ledger, true, None, global_scope.clone())
        .unwrap();
    cort::lifecycle_store::act_with_scope(
        f.root(),
        &f.ledger,
        cort::lifecycle_store::Verb::Wrong,
        &g.id,
        cort::lifecycle_store::Release {
            superseded_by: None,
            quote: Some("contradicted by the cited line".into()),
        },
        None,
        global_scope,
    )
    .unwrap();
    let recall = memory_store::recall_with(f.root(), "wronghere", &f.ledger).unwrap();
    assert!(recall.hits.is_empty());
    assert!(recall.global_match_kind.is_none());
    let keys =
        memory_store::recall_keys_with(f.root(), &["wronghere".to_string()], &f.ledger, false)
            .unwrap();
    assert!(keys["hits"].as_array().unwrap().is_empty());
    let all = counted(&f, "wronghere", &[], false, true);
    let hits = all.value["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["scope"], "global");
    assert_eq!(hits[0]["lifecycle"], "wrong");
    assert_eq!(
        all.hits_written.written, 0,
        "a wrong entry never gains strength"
    );
    assert!(use_rows(&f).is_empty());
}

#[test]
fn explicit_recall_emits_hit_rows_keyed_by_entry_project_per_scope() {
    // a18: full-term explicit recall writes hit rows through the single writer, keyed by
    // each entry's own stored project -- globals under GLOBAL_PROJECT, never the surfacing
    // project -- deduped per day by the PK.
    let f = Fixture::new();
    let p = record_project(&f, "pk", "alpha projhit");
    let g = record_global(&f, "gk", "alpha globhit").unwrap();
    let foreign = "f".repeat(64);
    let mut alias_global = g.clone();
    alias_global.id = "foreignglobal1".into();
    alias_global.key = "gk2".into();
    alias_global.claim = "alpha globhit two".into();
    // A global entry whose origin is a foreign project still keys under GLOBAL_PROJECT.
    alias_global.origin_project = Some(foreign.clone());
    f.insert(memory_store::global_project(), &alias_global);

    let report = counted(&f, "alpha", &[], false, false);
    assert_eq!(report.global_hits, 2);
    assert_eq!(report.hits_written.failed, 0);
    assert_eq!(report.hits_written.written, 3);
    let rows = use_rows(&f);
    assert_eq!(rows.len(), 3, "{rows:?}");
    let keyed = |entry: &str| rows.iter().find(|r| r.1 == entry).cloned();
    assert_eq!(keyed(&p.id).unwrap().0, f.project());
    assert_eq!(keyed(&g.id).unwrap().0, memory_store::global_project());
    assert_eq!(
        keyed(&alias_global.id).unwrap().0,
        memory_store::global_project()
    );
    for row in &rows {
        assert_eq!(row.3, "hit");
        assert_eq!(row.2.len(), 10, "YYYY-MM-DD day: {row:?}");
        assert!(row.2.contains('-'));
    }
    // Repeat same-day recall: one row per entry still (PK dedup).
    let again = counted(&f, "alpha", &[], false, false);
    assert_eq!(again.hits_written.failed, 0);
    assert_eq!(use_rows(&f).len(), 3);

    // Keys never calls the writer; a partial-only recall writes nothing.
    let keys_fixture = Fixture::new();
    record_project(&keys_fixture, "pk", "alpha beta gamma");
    record_global(&keys_fixture, "gk", "alpha beta gamma").unwrap();
    let keys = counted(&keys_fixture, "k", &[], true, false);
    assert_eq!(keys.global_hits, 1);
    assert_eq!(keys.hits_written.written, 0);
    assert!(use_rows(&keys_fixture).is_empty());
    let partial = counted(&keys_fixture, "alpha delta epsilon zeta", &[], false, false);
    assert_eq!(partial.hits_written.written, 0);
    assert!(use_rows(&keys_fixture).is_empty());
}

#[test]
fn hit_writer_skips_wide_full_term_and_hidden_selections() {
    // 2c's bound checked in the writer: a full-term selection over 5 hits for a scope
    // writes nothing for that scope; an --all recall surfacing a hidden entry does not
    // strengthen it.
    let f = Fixture::new();
    for n in 0..6 {
        record_project(&f, &format!("wide{n}"), "alpha wide");
    }
    let report = counted(&f, "alpha wide", &[], false, false);
    assert_eq!(report.value["hits"].as_array().unwrap().len(), 6);
    assert_eq!(report.hits_written.written, 0);
    assert!(use_rows(&f).is_empty());

    let g = Fixture::new();
    let live = record_project(&g, "live", "alpha live");
    let shelved = record_project(&g, "shelved", "alpha shelved");
    cort::lifecycle_store::switch_with(g.root(), &g.ledger, true, None).unwrap();
    cort::lifecycle_store::act_with(
        g.root(),
        &g.ledger,
        cort::lifecycle_store::Verb::Archive,
        &shelved.id,
        cort::lifecycle_store::Release {
            superseded_by: None,
            quote: Some("release evidence".into()),
        },
        None,
    )
    .unwrap();
    let report = counted(&g, "alpha", &[], false, true);
    let hits = report.value["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "--all shows the archived entry labelled");
    let rows = use_rows(&g);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1, live.id);
}

#[test]
fn also_multi_query_merges_globals_per_query() {
    let f = Fixture::new();
    let p1 = record_project(&f, "p1", "alphaone proj");
    let p2 = record_project(&f, "p2", "alphatwo proj");
    let g1 = record_global(&f, "g1", "alphaone glob").unwrap();
    let g2 = record_global(&f, "g2", "alphatwo glob").unwrap();
    let queries = vec!["alphaone".to_string(), "alphatwo".to_string()];
    let report = memory_store::recall_many_with(f.root(), &queries, &f.ledger, false).unwrap();
    let q0 = &report["queries"][0];
    assert_eq!(q0["hits"].as_array().unwrap().len(), 2);
    assert_eq!(q0["hits"][0]["id"], p1.id);
    assert_eq!(q0["hits"][1]["id"], g1.id);
    assert_eq!(q0["global_match_kind"], "all");
    let q1 = &report["queries"][1];
    assert_eq!(q1["hits"][1]["id"], g2.id);
    let top: Vec<_> = report["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        top,
        [p1.id.clone(), g1.id.clone(), p2.id.clone(), g2.id.clone()]
    );
    assert_eq!(report["hits"][1]["scope"], "global");
    assert_eq!(report["hits"][1]["origin_project"], f.project());
    assert!(report.get("global_omitted").is_none());
}

#[test]
fn keys_layer1_global_rows_carry_scope_origin_and_lean_prefix() {
    let f = Fixture::new();
    let p = record_project(&f, "projkey", "alpha proj");
    let g = record_global(&f, "globkey", "alpha glob").unwrap();
    let report =
        memory_store::recall_keys_with(f.root(), &["key".to_string()], &f.ledger, false).unwrap();
    let hits = report["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], p.id);
    assert!(hits[0].get("scope").is_none());
    assert_eq!(hits[1]["id"], g.id);
    assert_eq!(hits[1]["scope"], "global");
    assert_eq!(hits[1]["origin"], f.project()[..8].to_string());
    assert_eq!(report["queries"][0]["global_match_kind"], "all");
    let lean = memory_store::render_keys_lean(&report);
    let lines: Vec<&str> = lean.lines().collect();
    assert!(lines[0].starts_with("projkey\t"), "{}", lines[0]);
    assert!(lines[1].starts_with("global:globkey\t"), "{}", lines[1]);
    assert_eq!(
        lines[1].split('\t').count(),
        5,
        "exactly five fields survive lean"
    );
}

#[test]
fn global_search_failure_degrades_to_project_only_recall() {
    // An undecodable global ledger (a suspect screen row that the whole read cannot decode)
    // must not fail project recall: the project answer stands alone.
    let f = Fixture::new();
    let p = record_project(&f, "pk", "alpha projonly");
    let global = memory_store::global_project().to_string();
    // The chain index's json_extract refuses malformed JSON at INSERT; drop it like the
    // legacy-duplicate fixtures do, so the undecodable row lands.
    f.sql("DROP INDEX IF EXISTS project_memory_chain");
    f.sql(&format!(
        "INSERT INTO project_memory VALUES ('{global}', 'badrow', '{{not json')"
    ));
    let recall = memory_store::recall_with(f.root(), "alpha", &f.ledger).unwrap();
    assert_eq!(recall.hits.len(), 1);
    assert_eq!(recall.hits[0].entry.id, p.id);
    assert!(recall.global_match_kind.is_none());
    assert!(recall.global_omitted.is_none());
    let report = counted(&f, "alpha", &[], false, false);
    assert_eq!(report.global_hits, 0);
    let rows = use_rows(&f);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, p.id);
}

#[test]
fn recalled_with_wake_path_stays_project_only_and_writes_nothing() {
    // a19/a18 (wake arm): the shared recalled_with both explicit recall and hook-wake's
    // related-memory use answers project-only, sends no global search trip, and writes no
    // use rows -- while explicit recall over the same topic finds the global.
    let f = Fixture::new();
    record_project(&f, "pk", "beta projwords");
    let g = record_global(&f, "gk", "globtopic onlyglobal").unwrap();
    let before = f.control.lock().unwrap().posts;
    let (recalled, _searched) = memory_store::recalled_with(
        f.root(),
        &["globtopic".to_string()],
        &f.ledger,
        false,
        cort::memory::Haystack::KeyClaim,
        false,
    )
    .unwrap();
    let posts = f.control.lock().unwrap().posts - before;
    match recalled {
        memory_store::Recalled::Hits(recalls) => {
            assert_eq!(recalls.len(), 1);
            assert!(
                recalls[0].hits.is_empty(),
                "wake related-memory is project-only"
            );
        }
        memory_store::Recalled::Suspect { .. } => panic!("a clean screen answers hits"),
    }
    assert_eq!(posts, 1, "one project search trip, no global trip: {posts}");
    assert!(use_rows(&f).is_empty(), "recalled_with writes no use rows");

    let explicit = memory_store::recall_with(f.root(), "globtopic", &f.ledger).unwrap();
    assert_eq!(explicit.hits.len(), 1);
    assert_eq!(explicit.hits[0].entry.id, g.id);
    assert_eq!(explicit.hits[0].scope.as_deref(), Some("global"));
}

#[test]
fn a_failing_use_write_still_returns_the_full_recall_and_counts_the_failure() {
    // a18: recall latency and success stay independent of the use write; the writer's
    // counts reach the caller for the usage row with no emission code in main.
    let f = Fixture::new();
    record_project(&f, "pk", "alpha projhit");
    record_global(&f, "gk", "alpha globhit").unwrap();
    // Post 1 is the project search, post 2 its score read, post 3 the global search, post 4
    // its score read, post 5 the writer's pipeline (2c §4.2 as amended 2026-12-15).
    f.arm(5, Action::Fail(503));
    let report = counted(&f, "alpha", &[], false, false);
    assert_eq!(report.value["hits"].as_array().unwrap().len(), 2);
    assert_eq!(report.global_hits, 1);
    assert_eq!(report.hits_written.written, 0);
    assert_eq!(report.hits_written.failed, 2);
    assert!(use_rows(&f).is_empty());

    // A missing use table is provisioned by the writer's own pipeline and retried once.
    let g = Fixture::new();
    record_project(&g, "pk", "alpha projhit");
    g.sql("DROP TABLE project_memory_use");
    let report = counted(&g, "alpha", &[], false, false);
    assert_eq!(report.hits_written.written, 1);
    assert_eq!(report.hits_written.failed, 0);
    assert_eq!(use_rows(&g).len(), 1);
}

/// Prime the lifecycle table and switch `project` on (2b t3 tests).
fn enabled_project(f: &Fixture) -> String {
    let project = f.project();
    f.ledger.read_with_lifecycle(&project).unwrap();
    f.lifecycle_on(&project);
    project
}

#[test]
fn record_tag_lands_tags_readable_via_fold() {
    // 2b t3 happy path (a10's record half): two tags in flag order land after the entry,
    // names stored lowercased, both readable through the one fold.
    let f = Fixture::new();
    let project = enabled_project(&f);
    let recorded = f
        .record_tagged(
            "deploy-key",
            "the deploy claim",
            &[],
            memory_store::RecordScope::Project,
            &["Area=Deploy", "env=prod"],
        )
        .unwrap();
    assert_eq!(recorded.tags_set, ["area", "env"]);
    assert_eq!(f.tag_event_count(&project), 2);
    let mut want = std::collections::BTreeMap::new();
    want.insert("area".to_string(), "Deploy".to_string());
    want.insert("env".to_string(), "prod".to_string());
    assert_eq!(f.folded_tags(&project, &recorded.entry.id), want);
}

#[test]
fn record_tag_switch_off_writes_no_entry() {
    // a21 (t3 half): a switch-off project refuses `record --tag` with
    // `memory_lifecycle_off` and writes NO entry either; a tagless record on the same
    // project is unchanged (the switch gates only the tagged form).
    let f = Fixture::new();
    let project = f.project();
    f.ledger.read_with_lifecycle(&project).unwrap();
    let refused = f
        .record_tagged(
            "off-key",
            "claim",
            &[],
            memory_store::RecordScope::Project,
            &["area=deploy"],
        )
        .unwrap_err();
    match refused {
        LedgerError::Refused { code, .. } => assert_eq!(code, "memory_lifecycle_off"),
        other => panic!("expected memory_lifecycle_off, got {other:?}"),
    }
    assert!(f.ledger.read(&project).unwrap().entries.is_empty());
    assert_eq!(f.tag_event_count(&project), 0);
    f.record("off-key", "claim", None).unwrap();
    assert_eq!(f.ledger.read(&project).unwrap().entries.len(), 1);
}

#[test]
fn record_tag_ignored_insert_writes_no_tag_orphans() {
    // a23, first half (rev2 B1's orphan leak): the entry insert is refused as today
    // and ZERO tag events land — a tag event must never name an entry that does not exist.
    let f = Fixture::new();
    let project = enabled_project(&f);
    // Chain taken: a rival with the same key/slot lands between the pre-read and the
    // insert, so the insert is ignored and `write_checked` answers ChainTaken.
    let rival = json!({"id":"rival","key":"choice","claim":"other","source":"decision.md",
        "source_line":1,"source_sha256":"hash","recorded_at":"1"})
    .to_string()
    .replace('\'', "''");
    // Posts: 1 enabled-check read, 2 pre-read, 3 the insert a rival precedes.
    f.arm(
        3,
        Action::Sql(format!(
            "INSERT INTO project_memory VALUES ('{project}', 'rival', '{rival}')"
        )),
    );
    let refused = f
        .record_tagged(
            "choice",
            "mine",
            &[],
            memory_store::RecordScope::Project,
            &["area=deploy"],
        )
        .unwrap_err();
    assert_eq!(
        refused,
        LedgerError::ChainTaken {
            key: "choice".into(),
            existing_id: "rival".into(),
            resolution: false,
        }
    );
    assert_eq!(
        f.tag_event_count(&project),
        0,
        "no tag orphans after ChainTaken"
    );

    // Supersedes missing: the predecessor id names nothing, refused as today, no tags.
    let g = Fixture::new();
    let gproject = enabled_project(&g);
    let refused = g
        .record_tagged(
            "choice",
            "mine",
            &["deadbeef".to_string()],
            memory_store::RecordScope::Project,
            &["area=deploy"],
        )
        .unwrap_err();
    assert!(
        matches!(refused, LedgerError::SupersedesMissing { .. }),
        "{refused:?}"
    );
    assert_eq!(g.tag_event_count(&gproject), 0);
    assert!(g.ledger.read(&gproject).unwrap().entries.is_empty());
}

#[test]
fn record_tag_mid_tag_failure_is_named_partial_and_completes() {
    // a23, second half: the entry landed, the second tag write is lost — the named
    // partial commit `memory_tag_not_recorded` with written/missing names and the
    // completing `tag` command, which then lands the rest idempotently.
    let f = Fixture::new();
    let project = enabled_project(&f);
    // Posts: 1 enabled-check read, 2 pre-read, 3 entry insert, 4 verification read,
    // 5 first tag write, 6 second tag write (lost), 7 the write's read-back.
    f.arm(6, Action::Fail(504));
    let refused = f
        .record_tagged(
            "partial-key",
            "claim",
            &[],
            memory_store::RecordScope::Project,
            &["area=deploy", "env=prod"],
        )
        .unwrap_err();
    let (code, message, detail) = match refused {
        LedgerError::Refused {
            code,
            message,
            detail,
        } => (code, message, detail),
        other => panic!("expected a named partial commit, got {other:?}"),
    };
    assert_eq!(code, "memory_tag_not_recorded");
    assert_eq!(detail["tags_written"], json!(["area"]));
    assert_eq!(detail["tags_missing"], json!(["env"]));
    let entry_id = detail["id"].as_str().unwrap().to_string();
    assert!(
        message.contains(&format!("cort memory tag {entry_id} env=prod")),
        "completing command named: {message}"
    );
    // The entry stands, carrying only the landed tag.
    let want: std::collections::BTreeMap<String, String> =
        [("area".to_string(), "deploy".to_string())]
            .into_iter()
            .collect();
    assert_eq!(f.folded_tags(&project, &entry_id), want);
    // The named completing command lands the rest.
    let done = cort::lifecycle_store::tag_with(
        f.root(),
        &f.ledger,
        &entry_id,
        &["env=prod".to_string()],
        &[],
        None,
    )
    .unwrap();
    assert_eq!(done["outcome"], "tagged");
    let want: std::collections::BTreeMap<String, String> = [
        ("area".to_string(), "deploy".to_string()),
        ("env".to_string(), "prod".to_string()),
    ]
    .into_iter()
    .collect();
    assert_eq!(f.folded_tags(&project, &entry_id), want);
}

#[test]
fn record_tag_validation_refusals_write_nothing() {
    // a8 as it applies to `record --tag` (§3.2, the one validation the `tag` verb
    // shares): duplicate names (case-insensitive), reserved names, caps, blank name,
    // empty value — each refused before any write, entry included.
    let f = Fixture::new();
    let project = enabled_project(&f);
    let long_name = format!("{}=1", "n".repeat(33));
    let long_value = format!("x={}", "v".repeat(65));
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["a=1", "A=2"], "memory_tag_invalid"),
        (vec!["machine=x"], "memory_tag_reserved"),
        (vec!["source=x"], "memory_tag_reserved"),
        (vec!["harness=x"], "memory_tag_reserved"),
        (vec!["=x"], "memory_tag_invalid"),
        (vec!["x="], "memory_tag_invalid"),
        (vec!["no-equals"], "memory_tag_invalid"),
        (vec!["a b=1"], "memory_tag_invalid"),
        (vec![long_name.as_str()], "memory_tag_invalid"),
        (vec![long_value.as_str()], "memory_tag_invalid"),
    ];
    for (tags, want_code) in cases {
        let refused = f
            .record_tagged(
                "valid-key",
                "claim",
                &[],
                memory_store::RecordScope::Project,
                &tags,
            )
            .unwrap_err();
        match refused {
            LedgerError::Refused { code, .. } => assert_eq!(code, want_code, "tags {tags:?}"),
            other => panic!("expected {want_code} for {tags:?}, got {other:?}"),
        }
    }
    assert!(f.ledger.read(&project).unwrap().entries.is_empty());
    assert_eq!(f.tag_event_count(&project), 0);
}

#[test]
fn record_tag_global_scope_lands_under_global() {
    // §3.1 scope threading: `--scope global` writes entry and tags under
    // GLOBAL_PROJECT, never the caller's namespace — and its switch is the global one.
    let f = Fixture::new();
    let caller = f.project();
    f.ledger.read_with_lifecycle(caller.as_str()).unwrap();
    let global = memory_store::global_project().to_string();
    f.ledger.read_with_lifecycle(&global).unwrap();
    f.lifecycle_on(&global);
    let recorded = f
        .record_tagged(
            "global-key",
            "Lesson: x. Evidence: y. Why it recurred: z. Rule: w.",
            &[],
            memory_store::RecordScope::Global,
            &["area=deploy"],
        )
        .unwrap();
    assert_eq!(
        recorded.entry.origin_project.as_deref(),
        Some(caller.as_str())
    );
    assert_eq!(f.tag_event_count(&global), 1);
    assert_eq!(f.tag_event_count(&caller), 0);
    let want: std::collections::BTreeMap<String, String> =
        [("area".to_string(), "deploy".to_string())]
            .into_iter()
            .collect();
    assert_eq!(f.folded_tags(&global, &recorded.entry.id), want);
    assert!(f.folded_tags(&caller, &recorded.entry.id).is_empty());
}

#[test]
fn record_tag_with_supersedes_gates_identically() {
    // §3.1: `--supersedes` combined with `--tag` — entry-first gating applies
    // identically (the new entry carries the tags; the superseded one does not).
    let f = Fixture::new();
    let project = enabled_project(&f);
    let first = f.record("choice", "A", None).unwrap();
    let recorded = f
        .record_tagged(
            "choice",
            "B",
            std::slice::from_ref(&first.id),
            memory_store::RecordScope::Project,
            &["area=deploy"],
        )
        .unwrap();
    assert_eq!(
        recorded.entry.supersedes.as_deref(),
        Some(first.id.as_str())
    );
    let want: std::collections::BTreeMap<String, String> =
        [("area".to_string(), "deploy".to_string())]
            .into_iter()
            .collect();
    assert_eq!(f.folded_tags(&project, &recorded.entry.id), want);
    assert!(f.folded_tags(&project, &first.id).is_empty());
}

#[test]
fn record_waiting_until_stores_the_date_and_expired_recall_marks_it() {
    // #29: `--waiting-until` lands on the entry; an expired date is marked on the
    // explicit-recall hit, a future one is not, and a malformed date is refused.
    let f = Fixture::new();
    let past = memory_store::record_optional_with_scope_waiting(
        f.root(),
        "ap101-index",
        "wait DBA build formal index",
        None,
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Project,
        Some("2000-01-01".into()),
    )
    .unwrap();
    assert_eq!(past.waiting_until.as_deref(), Some("2000-01-01"));
    let future = memory_store::record_optional_with_scope_waiting(
        f.root(),
        "ap101-other",
        "wait DBA build formal index",
        None,
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Project,
        Some("2999-01-01".into()),
    )
    .unwrap();
    let recall = memory_store::recall_all_with(f.root(), "DBA index", &f.ledger, false).unwrap();
    let hit = |id: &str| {
        recall
            .hits
            .iter()
            .find(|h| h.entry.id == id)
            .map(|h| serde_json::to_value(h).unwrap())
            .expect("hit")
    };
    assert_eq!(hit(&past.id)["waiting_until"], json!("2000-01-01"));
    assert!(hit(&future.id).get("waiting_until").is_none());
    let err = memory_store::record_optional_with_scope_waiting(
        f.root(),
        "ap101-bad",
        "wait DBA build formal index",
        None,
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Project,
        Some("2026-13-40".into()),
    )
    .unwrap_err();
    assert!(
        matches!(&err, LedgerError::Message(m) if m.starts_with("memory_waiting_until_invalid")),
        "{err:?}"
    );
    // The refused record wrote nothing under its key.
    let rows = f.ledger.read(&f.project()).unwrap();
    assert!(rows.entries.iter().all(|e| e.key != "ap101-bad"));
}
