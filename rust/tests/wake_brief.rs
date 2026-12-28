//! Tests for the wake brief's seeded lines and related-memory section (i19-t4, spec
//! `2026-12-10-wake-compact-defaults-design.md` §3.1, §4, §5, §13.10): the local seed file
//! read first with the `seed` event as fallback, the 8-line cap, the metadata-only output
//! line, a holder's seed shown read-only, targeted recall under its budget, and the usage
//! row's `source`. Against the in-memory Hrana remote like `wake.rs` / `wake_seed.rs`, with
//! the seed file under a temp base injected through the `run_with_seed` seams.

use cort::handoff;
use cort::memory_store::{self, Ledger};
use cort::remote::{SqliteTransport, Transport};
use cort::role_store::{self, Identity};
use cort::seed_store;
use cort::snap_seed::{ItemKind, Seed, SeedItem};
use cort::wake::{self, Source};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The default side reads every pre-zonein caller passes: an empty scan and the skipped
/// board (§6: seams never spawn).
fn skipped_sides() -> cort::zonein::SideReads {
    cort::zonein::SideReads::Provided(
        cort::zonein::ScanInput::default(),
        cort::zonein::BoardView::skipped(),
    )
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

fn bg_item(id: &str, text: &str) -> SeedItem {
    SeedItem {
        kind: ItemKind::Background,
        id: id.into(),
        text: text.into(),
        fire_at_ns: None,
        output_path: None,
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
    host: String,
    seed_base: PathBuf,
}

fn git_origin(root: &Path, name: &str) {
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
            .current_dir(root)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        git_origin(temp.path(), "wake-brief");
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
        role_store::who_with(temp.path(), &ledger).unwrap();
        let host = Identity::new(Some("probe"), None, Some("a")).unwrap().host;
        let seed_base = temp.path().join("seedbase");
        Fixture {
            _temp: temp,
            ledger,
            inner,
            host,
            seed_base,
        }
    }

    fn root(&self) -> &Path {
        self._temp.path()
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

    fn insert_table(&self, table: &str, id: &str, body: &Value) {
        let project = memory_store::project(self.root()).unwrap();
        self.sql(&format!(
            "INSERT INTO {table} VALUES ('{project}', '{id}', '{}')",
            body.to_string().replace('\'', "''")
        ));
    }

    fn assign_here(&self, role: &str) {
        let identity = Identity::new(Some("human"), None, Some("a")).unwrap();
        role_store::assign_with(
            self.root(),
            role,
            &self.host,
            &identity,
            Some("human"),
            None,
            &self.ledger,
        )
        .unwrap();
    }

    /// Claim `role` for `session` through a startup hook wake.
    fn claim(&self, role: &str, session: &str) {
        self.assign_here(role);
        let result = self.wake_seed(session, Source::Startup, None);
        assert_eq!(result.lease, Some("claimed"), "{result:?}");
    }

    fn wake_seed(
        &self,
        session: &str,
        source: Source,
        no_claim: Option<&'static str>,
    ) -> cort::wake::WakeResult {
        wake::run_with_seed(
            &self.ledger,
            self.root(),
            session,
            source,
            Some("glm-5.3"),
            None,
            no_claim,
            &self.seed_base,
            skipped_sides(),
        )
    }

    fn snap(&self, role: &str, session: &str, texts: &[&str]) {
        cort::handoff_store::snap_with(
            self.root(),
            cort::handoff_store::SnapArgs {
                role: role.into(),
                session: session.into(),
                items: texts
                    .iter()
                    .map(|t| handoff::HandoffItem {
                        text: t.to_string(),
                        probe: None,
                        until: None,
                        status: None,
                        why: None,
                        origin: None,
                    })
                    .collect(),
                harness: None,
            },
            &self.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap();
    }

    fn write_local_seed(&self, session: &str, items: Vec<SeedItem>) {
        let mut seed = Seed {
            items,
            ..Seed::default()
        };
        seed_store::write_seed(&self.seed_base, session, &mut seed).unwrap();
    }

    fn insert_seed_event(&self, id: &str, role: &str, session: &str, texts: &[(&str, &str)]) {
        let items: Vec<Value> = texts
            .iter()
            .map(|(item_id, text)| json!({"kind": "background", "id": item_id, "text": text}))
            .collect();
        self.insert_table(
            "project_handoffs",
            id,
            &json!({
                "id": id, "kind": "seed", "role": role, "session": session,
                "items": items, "recorded_at": now_ns().to_string(),
            }),
        );
    }

    fn entry(&self, id: &str, key: &str, claim: &str) {
        let body = json!({"id":id,"key":key,"claim":claim,"source":"s","source_line":1,
            "source_sha256":"","unsourced":true,"recorded_at":"100"});
        self.insert_table("project_memory", id, &body);
    }
}

fn text(result: &cort::wake::WakeResult) -> &str {
    result.text.as_deref().expect("a brief was printed")
}

// ---------------------------------------------------------------------------------------------
// Seeded lines (§3.1, §4)
// ---------------------------------------------------------------------------------------------

#[test]
fn local_seed_is_read_first_and_its_output_line_comes_from_metadata_only() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // The output file's content must never be read: it is unreadable (mode 000) while its
    // metadata still stats, so a content read would fail where a stat succeeds.
    let out_path = f.root().join("task-output.log");
    let content = "output-content-xyz";
    fs::write(&out_path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&out_path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let out_len = fs::metadata(&out_path).unwrap().len();
    let missing = f.root().join("gone.log");
    let mut first = bg_item("t1", "background t1: local work");
    first.output_path = Some(out_path.to_string_lossy().into_owned());
    let mut second = bg_item("t2", "background t2: gone work");
    second.output_path = Some(missing.to_string_lossy().into_owned());
    f.write_local_seed("s1", vec![first, second]);
    // A newer db seed event stands beside the file; the file wins (§3.1).
    f.insert_seed_event(
        "aaaa000000000001",
        "dev",
        "s1",
        &[("dbt", "background dbt: from db")],
    );

    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(t.contains("- background t1: local work"), "{t}");
    assert!(
        t.contains(&format!(
            "output: {} ({out_len} bytes, modified ",
            out_path.display()
        )),
        "{t}"
    );
    assert!(t.contains("- background t2: gone work"), "{t}");
    assert!(
        t.contains(&format!("output: {} (unavailable)", missing.display())),
        "a missing output file says so instead of vanishing: {t}"
    );
    assert!(
        !t.contains("from db"),
        "the local file beats the event: {t}"
    );
    assert!(
        !t.contains("output-content-xyz"),
        "the output file's content is never read: {t}"
    );
    assert_eq!(result.source, Some("compact"));
    assert_eq!(result.seeded_lines, 2);
    let fields = wake::row_fields(&result);
    assert_eq!(fields["source"], "compact");
    assert_eq!(fields["seeded_lines"], 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn db_seed_event_is_the_fallback_only_when_the_local_file_is_missing() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.insert_seed_event(
        "aaaa000000000002",
        "dev",
        "s1",
        &[("dbt", "background dbt: from the event")],
    );
    for source in [Source::Compact, Source::Resume] {
        let result = f.wake_seed("s1", source, None);
        let t = text(&result);
        assert!(t.contains("- background dbt: from the event"), "{t}");
        assert!(
            !t.contains("output:"),
            "db items carry no path, so no output line: {t}"
        );
    }
}

#[test]
fn seeded_lines_stop_at_eight_then_a_count_and_handoff_list() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    let items: Vec<SeedItem> = (0..10)
        .map(|n| bg_item(&format!("t{n}"), &format!("background t{n}: job{n}")))
        .collect();
    f.write_local_seed("s1", items);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    for n in 0..8 {
        assert!(t.contains(&format!("job{n}")), "job{n} shown: {t}");
    }
    // The 9th and 10th seeded lines are not shown (the related query still reads the
    // newest seed item, job9, so that word may appear in its none-for line).
    assert!(!t.contains("- background t8:"), "{t}");
    assert!(!t.contains("- background t9:"), "{t}");
    assert!(
        t.contains("seeded: 8 of 10 shown; run cort handoff list"),
        "{t}"
    );
    assert_eq!(result.seeded_lines, 8);
}

#[test]
fn a_worker_after_compact_continues_with_no_role_then_its_seeded_items() {
    let f = Fixture::new();
    f.write_local_seed("worker1", vec![bg_item("bt", "background bt: worker job")]);
    let result = f.wake_seed("worker1", Source::Compact, Some("headless"));
    let t = text(&result);
    assert!(
        t.contains("continuing (no role)\n- background bt: worker job"),
        "{t}"
    );
}

#[test]
fn a_role_with_no_snap_and_no_seed_says_snap_none_on_compact() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(
        t.contains("snap: none for this session yet; run cort snap --item \"<text>\""),
        "{t}"
    );
    assert!(!t.contains("related memory"), "{t}");
}

// ---------------------------------------------------------------------------------------------
// The holder's seed (§3.1)
// ---------------------------------------------------------------------------------------------

#[test]
fn a_same_place_unslept_holders_seed_is_read_only_and_gone_once_it_sleeps() {
    let f = Fixture::new();
    f.assign_here("dev");
    // A holder on this same seat and pane (its events carry both, #41 B), with a snap and
    // a seed of its own -- it never slept, so a same-place reader reads it as ended and
    // shows the note and seed read-only beside its adoptable snap items.
    let place = cort::handoff::Place {
        seat: Some(format!("{}/bsrthink", cort::measure::host_name())),
        pane: Some("%1".into()),
    };
    let seat = place.seat.clone().unwrap();
    f.insert_table(
        "project_handoffs",
        "c000000000000001",
        &json!({
            "id": "c000000000000001", "kind": "snap", "role": "dev",
            "session": "holder1",
            "items": [{"text": "holder snap work"}],
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
            "seat": seat, "pane": "%1",
        }),
    );
    f.insert_table(
        "project_handoffs",
        "aaaa000000000003",
        &json!({
            "id": "aaaa000000000003", "kind": "seed", "role": "dev",
            "session": "holder1",
            "items": [{"kind": "background", "id": "ht", "text": "background ht: holder seeded work"}],
            "recorded_at": now_ns().to_string(),
            "seat": seat, "pane": "%1",
        }),
    );

    let result = wake::run_with_seed_place(
        &f.ledger,
        f.root(),
        "obs1",
        Source::Startup,
        Some("glm-5.3"),
        Some("dev"),
        None,
        &f.seed_base,
        skipped_sides(),
        &place,
    );
    let t = text(&result);
    assert!(t.contains("ended without a sleep"), "{t}");
    assert!(t.contains("note and seed (read-only):"), "{t}");
    assert!(t.contains("- background ht: holder seeded work"), "{t}");
    assert!(
        !t.contains("output:"),
        "no path leaves the holder's machine: {t}"
    );
    // The snap items are adoptable; the seed's items are not (no ids, never adoptable).
    assert!(t.contains("- c000000000000001:0 holder snap work ("), "{t}");
    assert!(
        t.contains("adopt: cort handoff adopt <id> --session obs1"),
        "{t}"
    );
    assert_eq!(result.seeded_lines, 1);

    // The holder slept: its note and seed are gone with them (its own sleep clears its
    // seed), and only its sleep's items remain adoptable.
    f.insert_table(
        "project_handoffs",
        "c000000000000002",
        &json!({
            "id": "c000000000000002", "kind": "sleep", "role": "dev",
            "session": "holder1",
            "items": [{"text": "holder snap work", "status": "unhandled"}],
            "recorded_at": now_ns().to_string(),
            "seat": seat, "pane": "%1",
        }),
    );
    let result = wake::run_with_seed_place(
        &f.ledger,
        f.root(),
        "obs1",
        Source::Startup,
        Some("glm-5.3"),
        Some("dev"),
        None,
        &f.seed_base,
        skipped_sides(),
        &place,
    );
    let t = text(&result);
    assert!(
        !t.contains("holder seeded work"),
        "gone once the holder slept: {t}"
    );
    assert!(
        t.contains("holder snap work"),
        "its sleep's item stands: {t}"
    );
    assert_eq!(result.seeded_lines, 0);
}
// ---------------------------------------------------------------------------------------------
// Related memory (§5)
// ---------------------------------------------------------------------------------------------

#[test]
fn related_hits_are_capped_at_five_with_claims_cut_at_120_bytes_inside_1200() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    for n in 1..=7 {
        f.entry(
            &format!("dw{n:02}"),
            &format!("dw-key-{n:02}"),
            &format!("deploywidget {} TAILMARKER{n}", "x".repeat(150)),
        );
    }
    f.snap("dev", "s1", &["deploywidget"]);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    let section = t
        .split("related memory (from your in-flight items):")
        .nth(1)
        .expect("the related section");
    let section = section.split("\nmore:").next().unwrap();
    assert!(section.len() <= 1200, "{} bytes: {section}", section.len());
    for n in 1..=5 {
        assert!(t.contains(&format!("dw-key-{n:02}")), "{t}");
        // 2c §2.2.1: every related line carries its entry's id token after the evidence.
        assert!(t.contains(&format!("(unsourced) dw{n:02}")), "{t}");
    }
    assert!(!t.contains("dw-key-06") && !t.contains("dw-key-07"), "{t}");
    assert!(
        !t.contains("TAILMARKER"),
        "the claim is cut at 120 bytes: {t}"
    );
    let first_line = t
        .lines()
        .find(|line| line.starts_with("- dw-key-01:"))
        .expect("the first hit line");
    // 2c §2.2.1: the line ends ` (<evidence>) <id8>` — here the full non-hex id.
    let claim = first_line
        .strip_prefix("- dw-key-01: ")
        .unwrap()
        .strip_suffix(" (unsourced) dw01")
        .expect("the evidence label and id token");
    assert_eq!(claim.len(), 120, "{claim}");
    assert_eq!(result.related_outcome, Some("hits"));
    assert_eq!(result.related_hits, 5);
}

#[test]
fn related_line_marks_a_long_quiet_expired_hit_without_excluding_it() {
    // Visibility degrade (2026-12-16): with the lifecycle switch on 80d ago, an entry
    // recorded 70d ago is short-term-expired and quiet ≥60d (empty trail table, so fold
    // activity is the last activity). Its related line carries ` [stale]` and still
    // shows; the fresh hit for the same words carries no mark.
    let f = Fixture::new();
    f.claim("dev", "s1");
    let now = now_ns();
    let day = 86_400_000_000_000i128;
    f.sql("CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT, entry TEXT, day TEXT, kind TEXT)");
    f.insert_table(
        "project_memory_lifecycle",
        "on1",
        &json!({"id":"on1","kind":"on","entry":null,"recorded_at":(now - 80 * day).to_string()}),
    );
    for (id, key, recorded) in [
        ("stale01", "stale-widget", now - 70 * day),
        ("fresh01", "fresh-widget", now - day),
    ] {
        f.insert_table(
            "project_memory",
            id,
            &json!({"id":id,"key":key,"claim":"deploywidget explained","source":"s","source_line":1,
                "source_sha256":"","unsourced":true,"recorded_at":recorded.to_string()}),
        );
    }
    f.snap("dev", "s1", &["deploywidget"]);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    let stale_line = t
        .lines()
        .find(|line| line.starts_with("- stale-widget:"))
        .unwrap_or_else(|| panic!("the stale related line shows: {t}"));
    assert!(stale_line.ends_with(" [stale]"), "{stale_line}");
    let fresh_line = t
        .lines()
        .find(|line| line.starts_with("- fresh-widget:"))
        .expect("the fresh related line");
    assert!(!fresh_line.contains("[stale]"), "{fresh_line}");
    assert_eq!(result.related_outcome, Some("hits"));
}

#[test]
fn related_stale_line_keeps_its_suffix_inside_the_byte_cap_when_cut() {
    // The first related hit alone blows the 1200-byte section budget: its claim is cut,
    // but the line keeps ` <id8> [stale]` — the suffix length is reserved before the cut
    // (the waiting suffix's precedent), never spent past the cap.
    let f = Fixture::new();
    f.claim("dev", "s1");
    let now = now_ns();
    let day = 86_400_000_000_000i128;
    f.sql("CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT, entry TEXT, day TEXT, kind TEXT)");
    f.insert_table(
        "project_memory_lifecycle",
        "on1",
        &json!({"id":"on1","kind":"on","entry":null,"recorded_at":(now - 80 * day).to_string()}),
    );
    f.insert_table(
        "project_memory",
        "stale01",
        &json!({"id":"stale01","key":"stale-widget","claim":format!("deploywidget {}", "x".repeat(2000)),
            "source":"s","source_line":1,"source_sha256":"","unsourced":true,
            "recorded_at":(now - 70 * day).to_string()}),
    );
    f.snap("dev", "s1", &["deploywidget"]);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    let section = t
        .split("related memory (from your in-flight items):")
        .nth(1)
        .expect("the related section");
    let section = section.split("\nmore:").next().unwrap();
    assert!(section.len() <= 1200, "{} bytes: {section}", section.len());
    let line = section
        .lines()
        .find(|line| line.starts_with("- stale-widget:"))
        .expect("the cut stale line");
    assert!(line.ends_with(" stale01 [stale]"), "{line}");
    assert_eq!(result.related_hits, 1);
}

#[test]
fn related_query_skips_a_bare_background_item_and_prefers_snap_over_seed() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.entry("fb01", "fallback-key", "real fallback words here explained");
    f.snap(
        "dev",
        "s1",
        &["background b1: real fallback words here", "background b2"],
    );
    f.write_local_seed(
        "s1",
        vec![bg_item("st", "background st: seedonly words here")],
    );
    f.add_check();
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(
        t.contains("- fallback-key: real fallback words here explained (unsourced)"),
        "{t}"
    );
    assert!(
        !t.contains("none for \"seedonly"),
        "the snap item answers before the seed (the seed still shows above): {t}"
    );
    // The section is last: after the checks section, before the pointer tail.
    let checks_at = t.find("checks:").expect("the checks section");
    let related_at = t.find("related memory").expect("the related section");
    let pointer_at = t.find("\nmore: cort role who").expect("the pointer");
    assert!(checks_at < related_at && related_at < pointer_at, "{t}");
}

#[test]
fn related_query_falls_back_to_the_newest_usable_seed_item() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.write_local_seed(
        "s1",
        vec![
            bg_item("t1", "background t1: seeded recall words"),
            bg_item("t2", "background t2"),
        ],
    );
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    // The newest seeded item is bare (empty after stripping), so the query is the one
    // before it; with no matching entry the section says so, naming the query.
    assert!(
        t.contains("related memory: none for \"seeded recall words\""),
        "{t}"
    );
    assert_eq!(result.related_outcome, Some("none"));
    assert_eq!(result.related_hits, 0);
    let fields = wake::row_fields(&result);
    assert_eq!(fields["related_outcome"], "none");
    assert_eq!(fields["related_hits"], 0);
    assert!(
        !fields.to_string().contains("seeded recall words"),
        "the query never reaches the usage row: {fields}"
    );
}

#[test]
fn wake_related_memory_stays_project_only_when_only_a_global_matches() {
    // #20 t3 / a19: hook-wake's related-memory section goes through the shared bare
    // `recalled_with`, which never merges globals — a topic matching only a global lesson
    // still answers `none` here, while explicit recall over the same words finds it.
    let f = Fixture::new();
    f.claim("dev", "s1");
    let global = memory_store::record_optional_with_scope(
        f.root(),
        "globkey",
        "globtopic onlyglobal claim",
        None,
        &[],
        false,
        &f.ledger,
        memory_store::RecordScope::Global,
    )
    .unwrap();
    f.write_local_seed("s1", vec![bg_item("t1", "background t1: globtopic work")]);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(
        t.contains("related memory: none for \"globtopic work\""),
        "{t}"
    );
    assert!(!t.contains("globkey") && !t.contains("onlyglobal"), "{t}");
    assert_eq!(result.related_outcome, Some("none"));
    assert_eq!(result.related_hits, 0);

    let explicit = memory_store::recall_with(f.root(), "globtopic", &f.ledger).unwrap();
    assert_eq!(explicit.hits.len(), 1);
    assert_eq!(explicit.hits[0].entry.id, global.id);
    assert_eq!(explicit.hits[0].scope.as_deref(), Some("global"));
}

#[test]
fn related_query_on_startup_comes_from_the_items_offered_for_adoption() {
    let f = Fixture::new();
    f.assign_here("dev");
    cort::handoff_store::sleep_with(
        f.root(),
        cort::handoff_store::SleepArgs {
            role: "dev".into(),
            session: "old1".into(),
            items: vec![
                handoff::HandoffItem {
                    text: "oldest alpha words".into(),
                    probe: None,
                    until: None,
                    status: Some("unhandled".into()),
                    why: None,
                    origin: None,
                },
                handoff::HandoffItem {
                    text: "newest beta words".into(),
                    probe: None,
                    until: None,
                    status: Some("unhandled".into()),
                    why: None,
                    origin: None,
                },
            ],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let result = f.wake_seed("obs1", Source::Startup, None);
    let t = text(&result);
    assert!(
        t.contains("related memory: none for \"newest beta words\""),
        "{t}"
    );
}

#[test]
fn a_suspect_screen_ends_the_hook_section_but_the_cli_escalates_to_the_whole_read() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // A blank-id row trips the integrity screen; the whole read accepts it (#13.10's shape,
    // as in memory_search's suspect fixture).
    f.entry("   ", "spaced", "deploy under a blank id");
    f.entry("s1000001", "deploy-plan", "deploy plan on nuc");
    f.snap("dev", "s1", &["deploy plan"]);

    let hooked = f.wake_seed("s1", Source::Compact, None);
    let t = text(&hooked);
    assert!(
        t.contains("\nrelated memory: unavailable (suspect)\n"),
        "{t}"
    );
    assert_eq!(hooked.related_outcome, Some("suspect"));
    assert_eq!(hooked.related_hits, 0);

    let cli = wake::run_cli_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        false,
        Source::Compact,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(5),
        &f.seed_base,
        skipped_sides(),
    )
    .unwrap();
    let t = text(&cli.result);
    assert!(
        t.contains("- deploy-plan: deploy plan on nuc (unsourced)"),
        "{t}"
    );
    assert!(!t.contains("unavailable (suspect)"), "{t}");
    assert_eq!(cli.result.related_outcome, Some("hits"));
}

#[test]
fn a_related_search_error_is_one_line_and_never_replaces_the_brief() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.entry("e1000001", "deploy-plan", "deploy plan on nuc");
    f.snap("dev", "s1", &["deploy plan"]);
    // Refuse only the search's posts (they name project_memory); the main read, the renew
    // and the re-read still land.
    struct Flaky {
        inner: Arc<SqliteTransport>,
    }
    impl Transport for Flaky {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, cort::remote::RemoteError> {
            if String::from_utf8_lossy(body).contains("project_memory") {
                let down = SqliteTransport::new().unwrap();
                down.fail_next_status(504);
                return down.post(url, body, headers);
            }
            self.inner.post(url, body, headers)
        }
    }
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Flaky {
            inner: f.inner.clone(),
        }),
    )
    .unwrap();
    let result = wake::run_with_seed(
        &ledger,
        f.root(),
        "s1",
        Source::Compact,
        Some("glm-5.3"),
        None,
        None,
        &f.seed_base,
        skipped_sides(),
    );
    let t = text(&result);
    assert_eq!(result.outcome, "injected");
    assert!(t.contains("deploy plan"), "the brief itself stands: {t}");
    assert!(
        t.contains("related memory: unavailable (timeout); run cort memory recall \"deploy plan\""),
        "{t}"
    );
    assert_eq!(result.related_outcome, Some("unavailable"));
}

#[test]
fn related_search_is_skipped_when_the_wake_budget_is_spent() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.snap("dev", "s1", &["budget query words"]);
    // A 1.2 s watchdog leaves far less than the 3500 ms the search needs: skipped, with
    // the recall command naming the query, and no search spent.
    let result = wake::run_with_watchdog(
        &f.ledger,
        f.root(),
        "s1",
        Source::Compact,
        Some("glm-5.3"),
        None,
        None,
        &cort::probe::Trust::empty(),
        Duration::from_secs(2),
        Duration::from_secs(5),
        Instant::now(),
        Duration::from_millis(1_200),
    );
    let t = text(&result);
    assert!(
        t.contains(
            "related memory: skipped (budget); run cort memory recall \"budget query words\""
        ),
        "{t}"
    );
    assert_eq!(result.related_outcome, Some("skipped"));
    assert_eq!(wake::row_fields(&result)["related_outcome"], "skipped");
}

// ---------------------------------------------------------------------------------------------
// Usage row source (§7, t4)
// ---------------------------------------------------------------------------------------------

#[test]
fn fork_and_other_sources_behave_as_startup_and_keep_their_row_word() {
    let f = Fixture::new();
    f.assign_here("dev");
    let forked = f.wake_seed("fork1", Source::Fork, None);
    assert_eq!(
        forked.lease,
        Some("claimed"),
        "a fork claims like a startup"
    );
    assert_eq!(forked.source, Some("fork"));
    assert_eq!(wake::row_fields(&forked)["source"], "fork");

    let g = Fixture::new();
    g.assign_here("dev");
    let other = g.wake_seed("oth1", Source::Other, None);
    assert_eq!(
        other.lease,
        Some("claimed"),
        "an unknown source claims like a startup"
    );
    assert_eq!(wake::row_fields(&other)["source"], "other");
}

#[test]
fn an_empty_local_seed_file_is_authoritative_over_the_db_seed_event() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.insert_seed_event(
        "aaaa000000000004",
        "dev",
        "s1",
        &[("dbt", "background dbt: from db")],
    );
    // A present file with no items: no fallback to the event, and (no snap either) the
    // §2 snap: none line for a role this session holds.
    f.write_local_seed("s1", Vec::new());
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(
        !t.contains("from db"),
        "the empty file wins over the event: {t}"
    );
    assert!(
        t.contains("snap: none for this session yet; run cort snap --item \"<text>\""),
        "{t}"
    );
    assert_eq!(result.seeded_lines, 0);
}

#[test]
fn a_trimmed_session_reads_its_local_seed_file() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.write_local_seed(
        "s1",
        vec![bg_item("t1", "background t1: trimmed local work")],
    );
    let result = f.wake_seed("  s1  ", Source::Compact, None);
    let t = text(&result);
    assert!(t.contains("- background t1: trimmed local work"), "{t}");
}

#[test]
fn a_trimmed_session_finds_its_db_seed_event_when_no_local_file_exists() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.insert_seed_event(
        "aaaa000000000005",
        "dev",
        "s1",
        &[("dbt", "background dbt: from the event")],
    );
    let result = f.wake_seed("  s1  ", Source::Compact, None);
    let t = text(&result);
    assert!(
        t.contains("- background dbt: from the event"),
        "the same trimmed session looks the event up: {t}"
    );
}

#[test]
fn snap_none_shows_on_resume_even_when_other_sessions_items_are_adoptable() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // Another session's handed-over items stand open for adoption; s1 itself has
    // neither a snap nor a seed, so the snap: none line still shows on resume.
    cort::handoff_store::sleep_with(
        f.root(),
        cort::handoff_store::SleepArgs {
            role: "dev".into(),
            session: "old1".into(),
            items: vec![handoff::HandoffItem {
                text: "adoptable work left behind".into(),
                probe: None,
                until: None,
                status: Some("unhandled".into()),
                why: None,
                origin: None,
            }],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let result = f.wake_seed("s1", Source::Resume, None);
    let t = text(&result);
    assert!(
        t.contains("adoptable work left behind"),
        "the adoptable items are still offered: {t}"
    );
    assert!(
        t.contains("snap: none for this session yet; run cort snap --item \"<text>\""),
        "s1 has no snap and no seed of its own: {t}"
    );
}

#[test]
fn related_header_names_the_items_offered_on_startup_clear_fork_and_other() {
    for source in [Source::Startup, Source::Clear, Source::Fork, Source::Other] {
        let f = Fixture::new();
        f.assign_here("dev");
        f.entry("hb01", "offered-key", "newest beta words explained");
        cort::handoff_store::sleep_with(
            f.root(),
            cort::handoff_store::SleepArgs {
                role: "dev".into(),
                session: "old1".into(),
                items: vec![handoff::HandoffItem {
                    text: "newest beta words".into(),
                    probe: None,
                    until: None,
                    status: Some("unhandled".into()),
                    why: None,
                    origin: None,
                }],
                harness: None,
            },
            &f.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap();
        let result = f.wake_seed("obs1", source, None);
        let t = text(&result);
        assert!(
            t.contains("related memory (from items offered to you):"),
            "{} names its source: {t}",
            source.as_str()
        );
        assert!(
            !t.contains("from your in-flight items"),
            "{} is not a continuing brief: {t}",
            source.as_str()
        );
        assert!(
            t.contains("- offered-key: newest beta words explained (unsourced) hb01"),
            "{t}"
        );
        assert_eq!(result.related_outcome, Some("hits"));
    }
}

#[test]
fn a_first_hit_alone_over_the_related_cap_is_cut_instead_of_reported_none() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // The key alone blows the 1200-byte section budget; the hit is real, so its line
    // is cut at a UTF-8 boundary to fit rather than reporting `none`.
    f.entry(
        "long01",
        &format!("longkey-{}", "k".repeat(1400)),
        "deploywidget claim words",
    );
    f.snap("dev", "s1", &["deploywidget"]);
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    let section = t
        .split("related memory (from your in-flight items):")
        .nth(1)
        .expect("the related section");
    let section = section.split("\nmore:").next().unwrap();
    assert!(section.len() <= 1200, "{} bytes: {section}", section.len());
    assert!(t.contains("- longkey-"), "the first hit shows, cut: {t}");
    // 2c §2.2.1: the first-hit-alone cut reserves the token first, so the cut line still
    // ends with its ` <id8>` (the full non-hex id here).
    assert!(
        t.contains(" long01"),
        "the cut line keeps its id token: {t}"
    );
    assert!(!t.contains("none for"), "{t}");
    assert_eq!(result.related_outcome, Some("hits"));
    assert_eq!(result.related_hits, 1);
}

#[test]
fn related_query_skips_a_bare_wake_up_item_for_the_next_snap_item() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.entry("fb02", "fallback-key", "real fallback words here explained");
    f.snap(
        "dev",
        "s1",
        &["real fallback words here", "wake-up at 09:30"],
    );
    let result = f.wake_seed("s1", Source::Compact, None);
    let t = text(&result);
    assert!(
        t.contains("- fallback-key: real fallback words here explained (unsourced)"),
        "the bare wake-up is skipped for the item before it: {t}"
    );
    assert!(!t.contains("none for \"wake-up"), "{t}");
}

/// The fit test (#21 §4): pressure enough that the note, the handoff and the seeded
/// sections all degrade, with a card big enough that the role section's full form is the
/// only thing standing between it and its degraded line. Every section is asserted by a
/// line only its degraded or its full form can produce, and the brief never falls to
/// `wake: the brief did not fit`.
#[test]
fn brief_at_the_cap_keeps_every_sections_degraded_line() {
    let f = Fixture::new();
    // A card at the 600-character field bound: the role section's full form (four long
    // field lines) is ~2.5 KB, so under the pressure below it still fits whole -- its
    // degraded `card: N fields set` line must not appear -- while the lease section keeps
    // its full `if coordinator absent: <text>` line instead of the degraded pointer.
    let field = |marker: &str| format!("{marker} {}", "x".repeat(600 - marker.len() - 1));
    f.define("dev", |a| {
        a.duties = Some(field("duties-marker"));
        a.keeps = Some(field("keeps-marker"));
        a.may = Some(field("may-marker"));
        a.must_not = Some(field("mustnot-marker"));
        a.answers_to = Some("coordinator".into());
        a.if_coordinator_absent = Some(field("absent-marker"));
    });
    f.claim("dev", "s1");
    // Twenty snap items at the 300-character bound: the continuation's full form alone
    // overflows the brief, so it must degrade to its one-line count.
    let snap_texts: Vec<String> = (0..20)
        .map(|i| format!("snap work item {i} {}", "s".repeat(280)))
        .collect();
    let snap_refs: Vec<&str> = snap_texts.iter().map(String::as_str).collect();
    f.snap("dev", "s1", &snap_refs);
    f.add_check();
    let mut items = Vec::new();
    for i in 0..8 {
        let path = f.root().join(format!("fitout{i}.log"));
        fs::write(&path, "x").unwrap();
        let mtime = fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        items.push(SeedItem {
            kind: ItemKind::Background,
            id: format!("q{i}"),
            text: format!("background q{i}: quiet work {i} {}", "q".repeat(260)),
            fire_at_ns: None,
            output_path: Some(path.display().to_string()),
            zoneout_output_bytes: Some(1),
            zoneout_output_mtime_ns: Some(mtime),
        });
    }
    let mut seed = Seed {
        items,
        // Twelve promised texts at ~300 bytes: the note's full form overflows what the
        // role and lease sections already spent, so it degrades to its first text plus
        // count.
        note: Some(cort::snap_seed::Note {
            doing: Some("doing the fit work".into()),
            next: Some("next the fit work".into()),
            promised: (0..12)
                .map(|i| format!("promised {i} {}", "p".repeat(290)))
                .collect(),
            waiting: vec!["w1".into(), "w2".into()],
            written_at_ns: now_ns() as i64,
        }),
        zoned_out_at_ns: Some(now_ns() as i64),
        transcript_path: None,
        note_cleared_at_ns: None,
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut seed).unwrap();
    let board = cort::zonein::BoardView {
        outcome: "ok",
        reason: None,
        names: vec!["reader".into()],
        basis: cort::board_identity::BASIS_AIB_NAME,
        pending: 9,
        new: 4,
        to_you: 2,
        plus: false,
        already: 0,
        messages: (0..5)
            .map(|i| cort::zonein::BoardMessage {
                board: "ops".into(),
                id: format!("{i}"),
                author: "alice".into(),
                title: format!("board title {i}"),
                is_new: i == 0,
                created_ms: i,
                to_you: i < 2,
                broadcast: false,
            })
            .collect(),
        conflict: Vec::new(),
        // The fit test drives the mail part alone: no dispatch call was made (#32 part 2).
        dispatch: cort::zonein::DispatchView::skipped(),
        squad: cort::zonein::SquadView::skipped(),
    };
    let result = wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        Source::Compact,
        Some("glm-5.3"),
        None,
        None,
        &f.seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), board),
    );
    let t = text(&result);
    assert!(!t.contains("wake: the brief did not fit"), "{t}");
    assert!(t.lines().count() <= 60, "{} lines:\n{t}", t.lines().count());
    assert!(t.len() <= 6000, "{} bytes", t.len());
    // Every section by a line only one of its forms can produce. Role and lease keep
    // their full forms (a field line; the absent text itself), and their degraded-only
    // lines are absent.
    assert!(t.contains("duties: duties-marker "), "{t}");
    assert!(!t.contains("card: 5 fields set"), "{t}");
    assert!(!t.contains("fields set; run cort role show"), "{t}");
    assert!(t.contains("if coordinator absent: absent-marker "), "{t}");
    assert!(
        !t.contains("if coordinator absent: run cort role show"),
        "{t}"
    );
    // Note degraded: first text with its (+15 more; …) parenthesis (16 texts in all);
    // the full form's `note (written …):` header is gone.
    assert!(
        t.contains("note: doing: doing the fit work (+15 more; cort zonein --session s1)"),
        "{t}"
    );
    assert!(!t.contains("note (written "), "{t}");
    // Handoff degraded: the one-line count, not the full form's `continuation (snap …)`.
    assert!(
        t.contains("handoff: continuation (20 items); run cort handoff list"),
        "{t}"
    );
    assert!(!t.contains("handoff: continuation (snap "), "{t}");
    // Seeded degraded: the counts line (with the board segment inside it); the full
    // form's header and per-item lines are gone.
    assert!(
        t.contains(
            "zonein: finished 0, running 0, quiet 8, open 0, wake-ups 0; board 9 pending for reader (2 to you, 4 new; AIB_NAME); cort zonein --session s1"
        ),
        "{t}"
    );
    assert!(!t.contains("zonein (since "), "{t}");
    // Checks full: the untrusted line with its `(not run)` wording; the degraded form's
    // counted repeat is absent.
    assert!(
        t.contains("checks: 1 untrusted (not run); run cort wake check list"),
        "{t}"
    );
    assert!(!t.contains("checks: 1 untrusted (1 untrusted)"), "{t}");
}

impl Fixture {
    fn define(&self, role: &str, edit: impl FnOnce(&mut cort::role::DefineArgs)) {
        let mut args = cort::role::DefineArgs {
            role: role.into(),
            ..Default::default()
        };
        edit(&mut args);
        role_store::define_with(self.root(), args, None, &self.ledger).unwrap();
    }

    /// One untrusted check, so the brief carries a checks section for the related
    /// section's ordering assertion.
    fn add_check(&self) {
        cort::wake_check_store::add_with(
            self.root(),
            cort::wake_check_store::AddArgs {
                name: "c-order".into(),
                probe: "true".into(),
                expect: None,
                if_missing: None,
                role: None,
                harness: None,
            },
            &self.ledger,
        )
        .unwrap();
    }
}
