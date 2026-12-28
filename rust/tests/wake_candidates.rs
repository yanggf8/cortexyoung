//! #28: candidate projects when a session starts in a directory with no project.
//! The merge runs against the in-memory Hrana remote every store test uses, with
//! the candidate inputs (data dir, claudecat cache, index registry, tmux target)
//! handed in as values, so no test reads the host's real directories.

use cort::memory_store::{self, Ledger, LedgerError};
use cort::project_candidates::{self, Inputs};
use cort::remote::{SqliteTransport, Transport};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

fn make_repo(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    for args in [
        vec!["init"],
        vec![
            "remote",
            "add",
            "origin",
            &format!("https://example.test/{name}.git"),
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
    root
}

struct World {
    _temp: tempfile::TempDir,
    base: PathBuf,
    repo_a: PathBuf,
    repo_b: PathBuf,
    bare: PathBuf,
    data: PathBuf,
    claudecat: PathBuf,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
    /// When this world was made, in seconds: the `fetched_at` of a fresh claudecat cache. Never read
    /// the clock for it after `inputs()`: a second later the cache is from the future and refused.
    started_s: i64,
}

impl World {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let repo_a = make_repo(&base, "alpha");
        let repo_b = make_repo(&base, "beta");
        let bare = base.join("bare");
        fs::create_dir(&bare).unwrap();
        let inner = Arc::new(SqliteTransport::new().unwrap());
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
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Shared(inner.clone())),
        )
        .unwrap();
        // Provisions the roles table once.
        cort::role_store::who_with(&repo_a, &ledger).unwrap();
        World {
            started_s: (now_ns() / 1_000_000_000) as i64,
            data: base.join("data"),
            claudecat: base.join("claudecat"),
            _temp: temp,
            base,
            repo_a,
            repo_b,
            bare,
            ledger,
            inner,
        }
    }

    fn project_a(&self) -> String {
        memory_store::project_from_git_origin(&self.repo_a).unwrap()
    }

    fn project_b(&self) -> String {
        memory_store::project_from_git_origin(&self.repo_b).unwrap()
    }

    fn sql(&self, sql: &str) -> Vec<Value> {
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

    fn role_rows(&self) -> usize {
        self.sql("SELECT id FROM project_roles").len()
    }

    fn insert_claim(&self, project: &str, session: &str, host: &str) -> String {
        let recorded_at = now_ns().to_string();
        let event = json!({
            "id": format!("c{:015x}", NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            "kind": "claim", "role": "coordinator", "session": session, "host": host,
            "model": "other-model", "account": "other-account",
            "recorded_at": recorded_at.clone(),
        });
        self.sql(&format!(
            "INSERT INTO project_roles VALUES ('{project}', '{}', '{}')",
            event["id"].as_str().unwrap(),
            event.to_string().replace('\'', "''")
        ));
        recorded_at
    }

    fn inputs(&self) -> Inputs {
        Inputs {
            data_dir: self.data.clone(),
            claudecat_dir: self.claudecat.clone(),
            indexed: vec![
                (self.repo_a.to_string_lossy().into_owned(), "alpha".into()),
                (self.repo_b.to_string_lossy().into_owned(), "beta".into()),
            ],
            tmux_target: None,
            host: "test-host".into(),
            now_ns: now_ns(),
            home: self.base.clone(),
        }
    }

    fn write_claudecat(&self, fetched_at: i64, rows: Vec<Value>) {
        fs::create_dir_all(&self.claudecat).unwrap();
        fs::write(
            self.claudecat.join("fleet-sessions.json"),
            json!({"fetched_at": fetched_at, "rows": rows}).to_string(),
        )
        .unwrap();
    }

    fn fleet_row(&self, session: &str, window: &str, dir: &Path) -> Value {
        self.fleet_row_dir(session, Some(window), &dir.to_string_lossy())
    }

    /// A cache row with an explicit (possibly null) window cell and a raw dir
    /// string, so `~/...` shapes and NULL windows can be spelled literally.
    fn fleet_row_dir(&self, session: &str, window: Option<&str>, dir: &str) -> Value {
        // host, session, window, dir, name, start, launcher, args, enabled,
        // updated_at, env, nudge, notify, squad, flagship, wake_on, group_name,
        // aib_aliases (claudecat SESSION_CELLS_OF_HOST_SQL cell order).
        json!([
            "test-host",
            session,
            window,
            dir,
            "n",
            "",
            "",
            "",
            true,
            0,
            "",
            "",
            "",
            "",
            null,
            "",
            "",
            ""
        ])
    }
}

fn refused(error: LedgerError) -> (String, Value) {
    match error {
        LedgerError::Refused { code, detail, .. } => (code.to_string(), detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_database_session_lease_in_one_indexed_project_is_the_unique_candidate() {
    // #30: a trusted unique with a local root auto-reads read-only instead of
    // refusing; the candidate detail it used to carry is asserted through
    // `resolve`/`unresolved_error` in the tests below.
    let w = World::new();
    let recorded_at = w.insert_claim(&w.project_a(), "sess-1", "nuc-host");
    let before = w.role_rows();

    let cli = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "sess-1", &w.inputs())
        .expect("a trusted unique auto-reads");
    assert_eq!(
        cli.json["resolved_project"]["root"],
        w.repo_a.display().to_string()
    );
    assert!(
        cli.json["resolved_project"]["basis"]
            .as_str()
            .unwrap()
            .contains("shared database: this session appears"),
        "{}",
        cli.json["resolved_project"]
    );
    assert_eq!(cli.json["read_only"], true);
    let text = cli.result.text.as_deref().unwrap();
    assert!(
        text.contains(&format!(
            "project: {} (via shared database: this session appears",
            w.repo_a.display()
        )),
        "{text}"
    );
    assert!(text.contains("role: coordinator (held)"), "{text}");
    assert!(text.contains("lease: held by this session"), "{text}");
    assert_eq!(w.role_rows(), before, "auto-read wrote to the ledger");

    // The resolution underneath still carries the candidate detail.
    let resolution =
        project_candidates::resolve_with_ledger("sess-1", &w.inputs(), Some(&w.ledger));
    assert_eq!(resolution.status, "unique");
    assert_eq!(resolution.database, "checked");
    let a = resolution
        .candidates
        .iter()
        .find(|c| c.project_id == w.project_a())
        .expect("alpha is a candidate");
    let db_basis = a
        .bases
        .iter()
        .find(|b| b.source == "database_session")
        .expect("the database basis stands");
    assert!(db_basis.trusted);
    assert_eq!(a.root.as_deref(), Some(w.repo_a.to_string_lossy().as_ref()));
    let coordinator = a.coordinator.as_ref().expect("the snapshot stands");
    assert_eq!(coordinator.host.as_deref(), Some("nuc-host"));
    assert_eq!(coordinator.state, "live");
    assert_eq!(coordinator.last_seen, recorded_at);
    assert!(coordinator.held_by_this_session);
}

#[test]
fn two_projects_naming_the_session_are_ambiguous() {
    let w = World::new();
    w.insert_claim(&w.project_a(), "sess-1", "nuc-host");
    w.insert_claim(&w.project_b(), "sess-1", "nuc-host");

    let error = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "sess-1", &w.inputs())
        .err()
        .unwrap();
    let (code, detail) = refused(error);
    assert_eq!(code, "project_unresolved");
    assert_eq!(detail["status"], "ambiguous");
    assert_eq!(detail["candidates"].as_array().unwrap().len(), 2);
}

#[test]
fn a_registry_and_database_disagreement_is_a_conflict_and_writes_nothing() {
    let w = World::new();
    // The local registry says alpha (validated); the database says beta.
    project_candidates::record_session_project(&w.data, "sess-1", &w.project_a(), &w.repo_a);
    w.insert_claim(&w.project_b(), "sess-1", "nuc-host");
    let before = w.role_rows();

    let error = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "sess-1", &w.inputs())
        .err()
        .unwrap();
    let (code, detail) = refused(error);
    assert_eq!(code, "project_unresolved");
    assert_eq!(detail["status"], "conflict", "{detail}");
    assert_eq!(w.role_rows(), before, "resolution wrote to the ledger");
}

#[test]
fn a_stale_or_moved_registry_record_is_never_trusted() {
    let w = World::new();
    project_candidates::record_session_project(&w.data, "sess-1", &w.project_a(), &w.repo_a);
    // Age the record past 30 days.
    let dir = w.data.join("session-projects");
    let file = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let mut value: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    value["resolved_at_ns"] = json!((now_ns() - 31 * 86_400_000_000_000i128) as i64);
    fs::write(&file, value.to_string()).unwrap();

    let mut inputs = w.inputs();
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution
        .candidates
        .iter()
        .find(|c| c.project_id == w.project_a())
        .expect("the stale record still lists alpha");
    assert!(
        a.bases.iter().all(|b| !b.trusted),
        "a stale record must not trust: {:?}",
        a.bases
    );
    assert!(resolution.trusted_unique().is_none());

    // Origin moved: re-record against alpha, then repoint alpha's origin.
    project_candidates::record_session_project(&w.data, "sess-1", &w.project_a(), &w.repo_a);
    assert!(Command::new("git")
        .current_dir(&w.repo_a)
        .args([
            "remote",
            "set-url",
            "origin",
            "https://example.test/moved.git"
        ])
        .output()
        .unwrap()
        .status
        .success());
    inputs.now_ns = now_ns();
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let moved = resolution
        .candidates
        .iter()
        .find(|c| c.bases.iter().any(|b| b.source == "session_registry"))
        .expect("the moved record still lists its project");
    assert!(
        moved.bases.iter().all(|b| !b.trusted),
        "a moved origin must not trust: {:?}",
        moved.bases
    );
}

#[test]
fn claudecat_cache_absent_malformed_or_stale_is_invisible_not_an_error() {
    let w = World::new();
    let inputs = w.inputs();

    // Absent (no file at all).
    let r = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(r
        .candidates
        .iter()
        .all(|c| !c.bases.iter().any(|b| b.source.starts_with("claudecat"))));

    // Malformed.
    fs::create_dir_all(&w.claudecat).unwrap();
    fs::write(w.claudecat.join("fleet-sessions.json"), "not json").unwrap();
    let r = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(r
        .candidates
        .iter()
        .all(|c| !c.bases.iter().any(|b| b.source.starts_with("claudecat"))));

    // Stale: fetched 8 days ago, past claudecat's own 7-day max age.
    let now_s = (now_ns() / 1_000_000_000) as i64;
    w.write_claudecat(now_s - 8 * 86_400, vec![w.fleet_row("s", "w", &w.repo_a)]);
    let r = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(
        r.candidates
            .iter()
            .all(|c| !c.bases.iter().any(|b| b.source.starts_with("claudecat"))),
        "a stale cache must be ignored: {:?}",
        r.candidates
    );
}

#[test]
fn a_tmux_matched_claudecat_row_and_a_fresh_afk_record_are_trusted() {
    let w = World::new();
    let now_s = (now_ns() / 1_000_000_000) as i64;
    w.write_claudecat(now_s, vec![w.fleet_row("bsrthink", "codex", &w.repo_a)]);
    // A fresh afk-coordinator record for the same session and project.
    let coord_dir = w.data.join("afk-coordinator");
    fs::create_dir_all(&coord_dir).unwrap();
    let key: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(w.project_a().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .chars()
            .take(16)
            .collect()
    };
    fs::write(coord_dir.join(key), "sess-1").unwrap();

    let mut inputs = w.inputs();
    inputs.tmux_target = Some("bsrthink:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    for source in ["claudecat_tmux", "afk_coordinator"] {
        assert!(
            a.bases.iter().any(|b| b.source == source && b.trusted),
            "{source} basis stands: {:?}",
            a.bases
        );
    }
    // #30: the hook auto-reads this locally-trusted unique instead of the old
    // one candidate line naming `--root`.
    let resolved = resolution
        .local_trusted_unique_project()
        .expect("the hook auto-read project");
    assert_eq!(resolved.root, w.repo_a.display().to_string());
    assert!(
        resolved.basis.contains("claudecat session registration"),
        "{}",
        resolved.basis
    );
}

#[test]
fn a_fresh_afk_record_matches_through_every_claudecat_row_not_only_the_reduced_ones() {
    let w = World::new();
    let now_s = (now_ns() / 1_000_000_000) as i64;
    w.write_claudecat(
        now_s,
        vec![
            w.fleet_row("bsrthink", "codex", &w.repo_a),
            w.fleet_row("other", "win", &w.repo_b),
        ],
    );
    let coord_dir = w.data.join("afk-coordinator");
    fs::create_dir_all(&coord_dir).unwrap();
    let key: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(w.project_a().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .chars()
            .take(16)
            .collect()
    };
    fs::write(coord_dir.join(key), "sess-1").unwrap();

    // No tmux pane and two registered projects: no claudecat basis at all, but
    // the session-specific afk record alone still trusts alpha.
    let resolution = project_candidates::resolve("sess-1", &w.inputs(), &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    assert!(
        a.bases
            .iter()
            .any(|b| b.source == "afk_coordinator" && b.trusted),
        "{:?}",
        a.bases
    );
    assert!(resolution.local_trusted_unique_project().is_some());
}

#[test]
fn a_database_only_candidate_without_a_local_root_says_so_instead_of_an_empty_command() {
    let w = World::new();
    w.insert_claim(&w.project_a(), "sess-1", "nuc-host");
    let mut inputs = w.inputs();
    inputs.indexed = vec![(w.repo_b.to_string_lossy().into_owned(), "beta".into())];

    let error = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "sess-1", &inputs)
        .err()
        .unwrap();
    let (code, detail) = refused(error);
    assert_eq!(code, "project_unresolved");
    assert_eq!(detail["status"], "unique");
    assert_eq!(detail["suggested_commands"], json!([]));
    let message = detail["message"].as_str().unwrap();
    assert!(message.contains("no local checkout"), "{message}");
    assert!(!message.trim_end().ends_with("run:"), "{message}");
}

#[test]
fn a_single_registered_project_for_this_host_is_a_unique_host_candidate() {
    let w = World::new();
    let now_s = (now_ns() / 1_000_000_000) as i64;
    w.write_claudecat(now_s, vec![w.fleet_row("bsrthink", "codex", &w.repo_a)]);

    // No tmux pane: every fresh row for this host resolves to one project dir.
    let resolution = project_candidates::resolve("sess-1", &w.inputs(), &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    assert!(a
        .bases
        .iter()
        .any(|b| b.source == "claudecat_unique_host" && b.trusted));

    // A second registered project for the host ends the shortcut.
    w.write_claudecat(
        now_s,
        vec![
            w.fleet_row("bsrthink", "codex", &w.repo_a),
            w.fleet_row("other", "codex", &w.repo_b),
        ],
    );
    let resolution = project_candidates::resolve("sess-1", &w.inputs(), &[], "unchecked", 0);
    assert!(
        resolution
            .candidates
            .iter()
            .all(|c| !c.bases.iter().any(|b| b.source.starts_with("claudecat"))),
        "two host projects must not guess: {:?}",
        resolution.candidates
    );
}

#[test]
fn an_unconfigured_database_leaves_local_candidates_marked_unchecked() {
    let w = World::new();
    project_candidates::record_session_project(&w.data, "sess-1", &w.project_a(), &w.repo_a);

    let error = project_candidates::unresolved_error("sess-1", &w.bare, &w.inputs(), None);
    let (code, detail) = refused(error);
    assert_eq!(code, "project_unresolved");
    assert_eq!(detail["database"], "unchecked");
    assert_eq!(detail["status"], "unique");
    assert_eq!(
        detail["suggested_commands"],
        json!([format!("cort wake --root {}", w.repo_a.display())])
    );
}

// ---- #30: ~/ expansion, window rules, auto-read --------------------------------

fn claudecat_bases<'a>(r: &'a project_candidates::Resolution, project: &str) -> Vec<&'a str> {
    r.candidates
        .iter()
        .find(|c| c.project_id == project)
        .map(|c| {
            c.bases
                .iter()
                .filter(|b| b.source.starts_with("claudecat"))
                .map(|b| b.source.as_str())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_tilde_dir_in_the_claudecat_cache_resolves_against_home() {
    let w = World::new();
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", Some("codex"), "~/alpha")],
    );
    let mut inputs = w.inputs();
    assert_eq!(inputs.home, w.base);
    inputs.tmux_target = Some("bsrthink:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    assert_eq!(
        a.root.as_deref(),
        Some(w.repo_a.to_string_lossy().as_ref()),
        "the candidate root is the expanded path, never the literal ~/"
    );
    assert!(a
        .bases
        .iter()
        .any(|b| b.source == "claudecat_tmux" && b.trusted));

    // A bare `~` is the home directory itself.
    let mut inputs = w.inputs();
    inputs.home = w.repo_a.clone();
    inputs.tmux_target = Some("bsrthink:codex".into());
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", Some("codex"), "~")],
    );
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.root.as_deref(), Some(w.repo_a.to_string_lossy().as_ref()));

    // No home at all: a `~/` row simply does not resolve.
    let mut inputs = w.inputs();
    inputs.home = PathBuf::new();
    inputs.tmux_target = Some("bsrthink:codex".into());
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", Some("codex"), "~/alpha")],
    );
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(
        claudecat_bases(&resolution, &w.project_a()).is_empty(),
        "a ~/ row without a home must not resolve: {:?}",
        resolution.candidates
    );
}

#[test]
fn a_null_window_row_matches_the_same_tmux_session_as_claudecat_session() {
    let w = World::new();
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", None, &w.repo_a.to_string_lossy())],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("bsrthink:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert_eq!(resolution.status, "unique");
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    assert!(a
        .bases
        .iter()
        .any(|b| b.source == "claudecat_session" && b.trusted));
    let resolved = resolution
        .trusted_unique_project()
        .expect("auto-read project");
    assert_eq!(resolved.root, w.repo_a.display().to_string());
    assert!(
        resolved
            .basis
            .contains("claudecat session registration (no window specified)"),
        "{}",
        resolved.basis
    );

    // An empty-string window cell is unspecified too.
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", Some(""), &w.repo_a.to_string_lossy())],
    );
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert!(a
        .bases
        .iter()
        .any(|b| b.source == "claudecat_session" && b.trusted));
}

#[test]
fn an_exact_window_match_wins_over_an_unspecified_row_for_the_same_session() {
    let w = World::new();
    w.write_claudecat(
        w.started_s,
        vec![
            w.fleet_row("s", "codex", &w.repo_a),
            w.fleet_row_dir("s", None, &w.repo_b.to_string_lossy()),
        ],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("s:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    let a = resolution.trusted_unique().expect("one trusted candidate");
    assert_eq!(a.project_id, w.project_a());
    assert!(a
        .bases
        .iter()
        .any(|b| b.source == "claudecat_tmux" && b.trusted));
    assert!(
        claudecat_bases(&resolution, &w.project_b()).is_empty(),
        "the unspecified row for beta must not speak once an exact row matched: {:?}",
        resolution.candidates
    );
}

#[test]
fn a_named_window_is_never_a_wildcard_for_another_window() {
    let w = World::new();
    w.write_claudecat(w.started_s, vec![w.fleet_row("s", "other", &w.repo_a)]);
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("s:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(
        claudecat_bases(&resolution, &w.project_a()).is_empty(),
        "a row for window `other` must not match pane window `codex`: {:?}",
        resolution.candidates
    );
    assert!(resolution.trusted_unique().is_none());
}

#[test]
fn two_unspecified_rows_for_one_session_naming_two_projects_trust_neither() {
    let w = World::new();
    w.write_claudecat(
        w.started_s,
        vec![
            w.fleet_row_dir("s", None, &w.repo_a.to_string_lossy()),
            w.fleet_row_dir("s", None, &w.repo_b.to_string_lossy()),
        ],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("s:codex".into());
    let resolution = project_candidates::resolve("sess-1", &inputs, &[], "unchecked", 0);
    assert!(claudecat_bases(&resolution, &w.project_a()).is_empty());
    assert!(claudecat_bases(&resolution, &w.project_b()).is_empty());
    assert!(resolution.trusted_unique().is_none());
}

/// The issue's exact cache row shape (bsrthink, window NULL, dir under `~/`)
/// auto-read through `cort wake` at a bare directory.
#[test]
fn the_issue_row_shape_bsrthink_null_window_tilde_dir_auto_reads_at_a_bare_directory() {
    let w = World::new();
    let portal = make_repo(&w.base.join("c"), "agent-portal-tpm");
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", None, "~/c/agent-portal-tpm")],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("bsrthink:codex".into());
    let before = w.role_rows();

    let cli = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "bsrthink", &inputs)
        .expect("the issue row shape auto-reads");
    assert_eq!(
        cli.json["resolved_project"]["root"],
        portal.display().to_string()
    );
    assert!(
        cli.json["resolved_project"]["basis"]
            .as_str()
            .unwrap()
            .contains("no window specified"),
        "{}",
        cli.json["resolved_project"]
    );
    assert_eq!(cli.json["read_only"], true);
    let text = cli.result.text.as_deref().unwrap();
    assert!(
        text.contains(&format!(
            "project: {} (via claudecat session registration (no window specified) matched by tmux session)",
            portal.display()
        )),
        "{text}"
    );
    assert!(text.contains("coordinator:"), "{text}");
    assert_eq!(w.role_rows(), before, "the auto-read wrote to the ledger");
}

#[test]
fn an_explicit_claim_at_a_bare_directory_stays_read_only_through_the_auto_read() {
    let w = World::new();
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("bsrthink", None, &w.repo_a.to_string_lossy())],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("bsrthink:codex".into());
    let before = w.role_rows();

    let cli = cort::wake::run_cli_with_candidates_role(
        &w.ledger,
        &w.bare,
        "sess-1",
        Some("coordinator"),
        true,
        &inputs,
    )
    .expect("the auto-read brief prints");
    assert_eq!(cli.json["read_only"], true);
    assert_eq!(
        cli.json["resolved_project"]["root"],
        w.repo_a.display().to_string()
    );
    let text = cli.result.text.as_deref().unwrap();
    assert!(
        text.contains(&format!("project: {} (via ", w.repo_a.display())),
        "{text}"
    );
    assert!(
        text.contains("lease: not claimed (read-only)"),
        "an explicit --claim through the auto-read must read as not claimed: {text}"
    );
    assert_eq!(w.role_rows(), before, "the forced read-only wrote a lease");
}

#[test]
fn a_registry_and_claudecat_disagreement_stays_a_conflict_refusal_and_writes_nothing() {
    let w = World::new();
    project_candidates::record_session_project(&w.data, "sess-1", &w.project_a(), &w.repo_a);
    w.write_claudecat(
        w.started_s,
        vec![w.fleet_row_dir("s", None, &w.repo_b.to_string_lossy())],
    );
    let mut inputs = w.inputs();
    inputs.tmux_target = Some("s:codex".into());
    let before = w.role_rows();

    let error = cort::wake::run_cli_with_candidates(&w.ledger, &w.bare, "sess-1", &inputs)
        .expect_err("a conflict still refuses");
    let (code, detail) = refused(error);
    assert_eq!(code, "project_unresolved");
    assert_eq!(detail["status"], "conflict", "{detail}");
    assert_eq!(w.role_rows(), before);
}

#[test]
fn a_normal_brief_carries_no_resolved_project() {
    let w = World::new();
    let trust = cort::probe::Trust::empty();
    let cli = cort::wake::run_cli_with(
        &w.ledger,
        &w.repo_a,
        "sess-1",
        None,
        false,
        cort::wake::Source::Startup,
        &trust,
        None,
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert!(cli.json.get("resolved_project").is_none(), "{}", cli.json);
    let text = cli.result.text.as_deref().unwrap();
    assert!(!text.contains("\nproject: "), "{text}");
}

#[test]
fn no_candidates_keeps_the_old_message_with_indexed_roots_appended() {
    let w = World::new();
    // A session nothing names, and an indexed root whose origin does not resolve.
    let gone = w.base.join("gone");
    fs::create_dir(&gone).unwrap();
    let mut inputs = w.inputs();
    inputs.indexed = vec![(gone.to_string_lossy().into_owned(), "gone".into())];

    let error = project_candidates::unresolved_error("sess-1", &w.bare, &inputs, None);
    match error {
        LedgerError::Message(message) => {
            assert!(
                message.starts_with("project needs an origin remote or CORT_MEMORY_PROJECT"),
                "{message}"
            );
            assert!(message.contains(&gone.display().to_string()), "{message}");
        }
        other => panic!("expected the plain message, got {other:?}"),
    }
}
