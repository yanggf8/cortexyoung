//! `cort zonein` and the after-compact brief view (#21 z3, spec
//! `2026-12-10-zoneout-zonein-design.md` §4-§7, §12): the `note` section, the seeded→zonein
//! switch with every full/degraded form, the §5 liveness states, the §12.9 board shapes
//! (the board is an input here; the real `aib` call is z4), the §7 usage counts, and the
//! verb itself (artificially absent database, sqlite-backed database, read-only).
//!
//! Library tests drive the `run_with_seed*` seams with `SideReads::Provided` -- a seam
//! never spawns. Binary tests drive the real verb, whose live scan thread runs against a
//! transcript written under the temp dir.

use cort::memory_store::{self, Ledger};
use cort::remote::{SqliteTransport, Transport};
use cort::role_store::{self, Identity};
use cort::seed_store;
use cort::snap_seed::{ItemKind, Note, Seed, SeedItem};
use cort::wake::{self, Source};
use cort::zonein::{BoardMessage, BoardView, ScanInput, SideReads};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

/// A zoneout stamp ten minutes ago.
fn stamp_ns() -> i64 {
    (now_ns() - 600_000_000_000) as i64
}

fn sample_note() -> Note {
    Note {
        doing: Some("building zonein".into()),
        next: Some("run the tests".into()),
        promised: vec!["report to the user".into(), "second promise".into()],
        waiting: vec!["CI".into()],
        written_at_ns: stamp_ns() - 60_000_000_000,
    }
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

fn wakeup_item(id: &str, text: &str) -> SeedItem {
    SeedItem {
        kind: ItemKind::Wakeup,
        id: id.into(),
        text: text.into(),
        fire_at_ns: Some(stamp_ns() + 3_600_000_000_000),
        output_path: None,
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    }
}

fn mtime_ns(path: &Path) -> i64 {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    modified.duration_since(UNIX_EPOCH).unwrap().as_nanos() as i64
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

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    host: String,
    seed_base: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        git_origin(temp.path(), "zonein");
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
        let ledger =
            Ledger::with_transport("https://example.test", "test", Box::new(Shared(inner)))
                .unwrap();
        role_store::who_with(temp.path(), &ledger).unwrap();
        let host = Identity::new(Some("probe"), None, Some("a")).unwrap().host;
        let seed_base = temp.path().join("seedbase");
        Fixture {
            _temp: temp,
            ledger,
            host,
            seed_base,
        }
    }

    fn root(&self) -> &Path {
        self._temp.path()
    }

    fn write_seed(&self, session: &str, seed: &Seed) {
        let mut seed = seed.clone();
        seed_store::write_seed(&self.seed_base, session, &mut seed).unwrap();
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

    fn claim(&self, role: &str, session: &str) {
        self.assign_here(role);
        let result = self.wake(
            session,
            Source::Startup,
            None,
            ScanInput::default(),
            BoardView::skipped(),
        );
        assert_eq!(result.lease, Some("claimed"), "{result:?}");
    }

    fn wake(
        &self,
        session: &str,
        source: Source,
        harness: Option<&str>,
        scan: ScanInput,
        board: BoardView,
    ) -> cort::wake::WakeResult {
        wake::run_with_seed_harness(
            &self.ledger,
            self.root(),
            session,
            source,
            Some("glm-5.3"),
            None,
            None,
            &self.seed_base,
            harness,
            SideReads::Provided(scan, board),
        )
    }
}

fn text(result: &cort::wake::WakeResult) -> &str {
    result.text.as_deref().expect("a brief")
}

fn board_msg(board: &str, id: &str, is_new: bool) -> BoardMessage {
    BoardMessage {
        board: board.into(),
        id: id.into(),
        author: "alice".into(),
        title: format!("title {id}"),
        is_new,
    }
}

/// §5's states, one item each, on a stamped compact with a note (§4, §7).
#[test]
fn stamped_compact_shows_the_note_zonein_liveness_and_counts() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    let out_dir = f.root().join("out");
    fs::create_dir(&out_dir).unwrap();
    // running (+N bytes): the file grew past its baseline.
    let grown = out_dir.join("grown.log");
    fs::write(&grown, "0123456789").unwrap();
    let mut grown_item = bg_item("grown", "background grown: compile");
    grown_item.output_path = Some(grown.display().to_string());
    grown_item.zoneout_output_bytes = Some(3);
    grown_item.zoneout_output_mtime_ns = Some(mtime_ns(&grown));
    // running (rewritten): smaller than baseline, mtime later than the baseline stamp.
    let rewritten = out_dir.join("rewritten.log");
    fs::write(&rewritten, "abc").unwrap();
    let mut rewritten_item = bg_item("rewritten", "background rewritten: test");
    rewritten_item.output_path = Some(rewritten.display().to_string());
    rewritten_item.zoneout_output_bytes = Some(100);
    rewritten_item.zoneout_output_mtime_ns = Some(1);
    // quiet: size and mtime both still the baseline.
    let quiet_path = out_dir.join("quiet.log");
    fs::write(&quiet_path, "same").unwrap();
    let mut quiet_item = bg_item("quiet", "background quiet: watch");
    quiet_item.output_path = Some(quiet_path.display().to_string());
    quiet_item.zoneout_output_bytes = Some(4);
    quiet_item.zoneout_output_mtime_ns = Some(mtime_ns(&quiet_path));
    // The quiet line's HH:MM is the file's mtime in local time (§5); assert its shape here
    // and its exact value through the brief's own line below.

    f.write_seed(
        "s1",
        &Seed {
            items: vec![
                bg_item("alpha", "background alpha: build"),
                grown_item,
                rewritten_item,
                quiet_item,
                bg_item("orphan", "background orphan: no path"),
                wakeup_item("w1", "wake-up at 09:30: poke"),
            ],
            note: Some(sample_note()),
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let mut ends = BTreeMap::new();
    ends.insert("alpha".to_string(), "completed".to_string());
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::ok(ends),
        BoardView::skipped(),
    );
    let t = text(&result);
    // The note section, full form, above the zonein view.
    assert!(t.contains("note (written "), "{t}");
    assert!(t.contains("doing: building zonein"), "{t}");
    assert!(t.contains("next: run the tests"), "{t}");
    assert!(t.contains("promised: report to the user"), "{t}");
    assert!(t.contains("promised: second promise"), "{t}");
    assert!(t.contains("waiting: CI"), "{t}");
    assert!(
        t.find("note (written ").unwrap() < t.find("zonein (since ").unwrap(),
        "{t}"
    );
    // Each state, in §5's words; the quiet one's check line follows it.
    assert!(t.contains("zonein (since "), "{t}");
    assert!(
        t.contains("finished completed: background alpha: build"),
        "{t}"
    );
    assert!(
        t.contains("running (output +7 bytes since zoneout): background grown: compile"),
        "{t}"
    );
    assert!(
        t.contains("running (output rewritten since zoneout): background rewritten: test"),
        "{t}"
    );
    assert!(
        t.lines()
            .any(|l| l.starts_with("quiet since ") && l.ends_with(": background quiet: watch")),
        "{t}"
    );
    assert!(
        t.contains(&format!("check: tail {}", quiet_path.display())),
        "{t}"
    );
    assert!(t.contains("open: background orphan: no path"), "{t}");
    assert!(t.contains("- wake-up at 09:30: poke"), "{t}");
    assert!(t.contains("board: skipped"), "{t}");
    // §7 counts: note age present, board pending left out under `skipped`.
    let counts = result.zonein.clone().expect("compact zonein counts");
    assert_eq!(counts.note, Some(true));
    assert!(
        counts.note_age_s.is_some_and(|age| age >= 660),
        "{counts:?}"
    );
    assert_eq!(counts.finished, Some(1), "{counts:?}");
    assert_eq!(counts.running, Some(2), "{counts:?}");
    assert_eq!(counts.quiet, Some(1), "{counts:?}");
    assert_eq!(counts.open, Some(1), "{counts:?}");
    assert_eq!(counts.wakeups, Some(1), "{counts:?}");
    assert_eq!(counts.board_outcome, Some("skipped"), "{counts:?}");
    assert_eq!(counts.board_pending, None, "{counts:?}");
    assert_eq!(counts.board_new, None, "{counts:?}");
    assert_eq!(counts.scan_outcome, Some("ok"), "{counts:?}");
    let row = cort::wake::row_fields(&result);
    assert_eq!(row["finished"], json!(1), "{row}");
    assert_eq!(row["board_outcome"], json!("skipped"), "{row}");
    assert!(row.get("board_pending").is_none(), "{row}");
}

/// A scan that hit its bound still judges by the ends it saw (§4.1, §6): `timeout` outcome,
/// the finished item finished, the unseen one judged by §5 states 2-4, never `open` by
/// default -- here it has a grown output, so it reads running.
#[test]
fn partial_window_scan_still_finishes_seen_tasks() {
    let f = Fixture::new();
    let out = f.root().join("grow.log");
    fs::write(&out, "0123456789").unwrap();
    let mut item = bg_item("beta", "background beta: compile");
    item.output_path = Some(out.display().to_string());
    item.zoneout_output_bytes = Some(2);
    item.zoneout_output_mtime_ns = Some(mtime_ns(&out));
    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build"), item],
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let mut ends = BTreeMap::new();
    ends.insert("alpha".to_string(), "failed".to_string());
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::timeout(ends),
        BoardView::skipped(),
    );
    let t = text(&result);
    assert!(
        t.contains("finished failed: background alpha: build"),
        "{t}"
    );
    assert!(
        t.contains("running (output +8 bytes since zoneout): background beta: compile"),
        "{t}"
    );
    assert!(t.contains("note: none written before this compact"), "{t}");
    let counts = result.zonein.clone().expect("counts");
    assert_eq!(counts.scan_outcome, Some("timeout"), "{counts:?}");
    assert_eq!(counts.note, Some(false), "{counts:?}");
    assert_eq!(counts.note_age_s, None, "{counts:?}");
}

/// The no-stamp compact form (§4): #19's lines, the unknown-during-compact tail, and the
/// board part without `new` marks; `snap: none` only without a stamp, without a note, and
/// with a role held.
#[test]
fn no_stamp_compact_form_and_snap_none_rules() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // Items, note, no stamp.
    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build")],
            note: Some(sample_note()),
            zoned_out_at_ns: None,
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let board = BoardView {
        outcome: "ok",
        reason: None,
        pending: 3,
        new: 2,
        plus: false,
        messages: vec![board_msg("ops", "7", true)],
    };
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::default(),
        board.clone(),
    );
    let t = text(&result);
    assert!(t.contains("- background alpha: build"), "{t}");
    assert!(
        t.contains("during compact: unknown (no zoneout stamp)"),
        "{t}"
    );
    assert!(t.contains("ops #7 alice title 7"), "{t}");
    assert!(!t.contains("[new]"), "{t}");
    assert!(t.contains("board: 3 pending"), "{t}");
    assert!(!t.contains("(2 new)"), "{t}");
    // No scan counts without a stamp (§12.11).
    let counts = result.zonein.clone().expect("counts");
    assert_eq!(counts.scan_outcome, None, "{counts:?}");
    assert_eq!(counts.finished, None, "{counts:?}");

    // No items, note present: `snap: none` is suppressed (§4).
    f.write_seed(
        "s1",
        &Seed {
            items: Vec::new(),
            note: Some(sample_note()),
            zoned_out_at_ns: None,
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::default(),
        board.clone(),
    );
    let t = text(&result);
    assert!(!t.contains("snap: none"), "{t}");
    assert!(
        t.contains("during compact: unknown (no zoneout stamp)"),
        "{t}"
    );

    // No items, no note, role held, no stamp: `snap: none` still prints (§4).
    f.write_seed(
        "s1",
        &Seed {
            items: Vec::new(),
            note: None,
            zoned_out_at_ns: None,
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake("s1", Source::Compact, None, ScanInput::default(), board);
    let t = text(&result);
    assert!(t.contains("snap: none for this session yet"), "{t}");
    assert!(t.contains("note: none written before this compact"), "{t}");
}

/// Resume gets the note and #19's seeded section, without the zonein view (§4); a resume
/// with no note prints no note section at all.
#[test]
fn resume_shows_the_note_without_the_zonein_view() {
    let f = Fixture::new();
    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build")],
            note: Some(sample_note()),
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let mut ends = BTreeMap::new();
    ends.insert("alpha".to_string(), "completed".to_string());
    let result = f.wake(
        "s1",
        Source::Resume,
        None,
        ScanInput::ok(ends),
        BoardView::skipped(),
    );
    let t = text(&result);
    assert!(t.contains("note (written "), "{t}");
    assert!(t.contains("- background alpha: build"), "{t}");
    assert!(!t.contains("zonein (since"), "{t}");
    assert!(!t.contains("during compact"), "{t}");
    assert!(!t.contains("finished completed"), "{t}");

    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build")],
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake(
        "s1",
        Source::Resume,
        None,
        ScanInput::default(),
        BoardView::skipped(),
    );
    let t = text(&result);
    assert!(!t.contains("note (written"), "{t}");
    assert!(!t.contains("note: none"), "{t}");
}

/// The gate (§1, §4): codex gets neither the note section nor the zonein view.
#[test]
fn codex_gets_neither_the_note_nor_the_zonein_view() {
    let f = Fixture::new();
    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build")],
            note: Some(sample_note()),
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake(
        "s1",
        Source::Compact,
        Some("codex"),
        ScanInput::default(),
        BoardView::skipped(),
    );
    let t = text(&result);
    assert!(!t.contains("note (written"), "{t}");
    assert!(!t.contains("zonein (since"), "{t}");
    assert!(!t.contains("board: skipped"), "{t}");
    assert!(t.contains("- background alpha: build"), "{t}");
    assert_eq!(result.zonein, None);
}

/// With a stamp the board part marks new messages and counts them (§4.2, §12.9); the
/// 8-item cap and its overflow line apply to the hook brief (§4).
#[test]
fn stamped_board_marks_new_and_the_hook_caps_at_eight_items() {
    let f = Fixture::new();
    let items: Vec<SeedItem> = (0..10)
        .map(|i| bg_item(&format!("t{i}"), &format!("background t{i}: work {i}")))
        .collect();
    f.write_seed(
        "s1",
        &Seed {
            items,
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let board = BoardView {
        outcome: "ok",
        reason: None,
        pending: 3,
        new: 1,
        plus: true,
        messages: vec![board_msg("ops", "7", true), board_msg("ops", "8", false)],
    };
    let result = f.wake("s1", Source::Compact, None, ScanInput::default(), board);
    let t = text(&result);
    assert!(t.contains("ops #7 alice [new] title 7"), "{t}");
    assert!(t.contains("ops #8 alice title 8"), "{t}");
    assert!(t.contains("board: 3+ pending (1 new)"), "{t}");
    assert!(t.contains("open: background t7: work 7"), "{t}");
    assert!(!t.contains("work 8"), "{t}");
    assert!(
        t.contains("zonein: 8 of 10 shown; cort zonein --session s1"),
        "{t}"
    );
}

/// `continuing (no role)` stays first, above the zonein header (§4).
#[test]
fn continuing_no_role_stays_above_the_zonein_header() {
    let f = Fixture::new();
    f.write_seed(
        "s1",
        &Seed {
            items: vec![bg_item("alpha", "background alpha: build")],
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::default(),
        BoardView::skipped(),
    );
    let t = text(&result);
    let continuing = t.find("continuing (no role)").expect("continuing line");
    let header = t.find("zonein (since ").expect("zonein header");
    assert!(continuing < header, "{t}");
}

/// Every §12.9 board degraded form, and §4's zero-counts-kept degraded zonein line, at the
/// pure renderer (the brief's full forms are covered through the seams above).
#[test]
fn board_degraded_and_full_shapes() {
    let ok = |pending: usize, new: usize, plus: bool| BoardView {
        outcome: "ok",
        reason: None,
        pending,
        new,
        plus,
        messages: vec![board_msg("ops", "7", true)],
    };
    // Degraded segments.
    assert_eq!(
        cort::zonein::board_segment(&ok(3, 1, false), true),
        "board 3 pending (1 new)"
    );
    assert_eq!(
        cort::zonein::board_segment(&ok(3, 1, true), true),
        "board 3+ pending (1 new)"
    );
    assert_eq!(
        cort::zonein::board_segment(&ok(3, 1, false), false),
        "board 3 pending"
    );
    assert_eq!(
        cort::zonein::board_segment(&ok(3, 1, true), false),
        "board 3+ pending"
    );
    assert_eq!(
        cort::zonein::board_segment(&ok(0, 0, false), true),
        "board 0 pending"
    );
    assert_eq!(
        cort::zonein::board_segment(&ok(0, 0, false), false),
        "board 0 pending"
    );
    assert_eq!(
        cort::zonein::board_segment(&BoardView::skipped(), true),
        "board skipped"
    );
    let exit3 = BoardView {
        outcome: "exit_3",
        reason: None,
        pending: 1,
        new: 1,
        plus: false,
        messages: vec![board_msg("ops", "9", true)],
    };
    assert_eq!(
        cort::zonein::board_segment(&exit3, true),
        "board unavailable (exit 3: connection or a board read failed)"
    );
    // Full lines: exit 3 lists its messages, then the unavailable line stands in for the
    // total; empty pending is one line either way.
    let exit3_lines = cort::zonein::board_lines(&exit3, true);
    assert_eq!(exit3_lines[0], "ops #9 alice [new] title 9");
    assert_eq!(
        exit3_lines[1],
        "board: unavailable (exit 3: connection or a board read failed)"
    );
    assert_eq!(
        cort::zonein::board_lines(
            &BoardView {
                outcome: "ok",
                reason: None,
                pending: 0,
                new: 0,
                plus: false,
                messages: Vec::new(),
            },
            true
        ),
        vec!["board: 0 pending".to_string()]
    );
    assert_eq!(
        cort::zonein::board_lines(&ok(2, 1, false), false),
        vec![
            "ops #7 alice title 7".to_string(),
            "board: 2 pending".to_string()
        ]
    );
    let other = BoardView {
        outcome: "exit_other",
        reason: Some("exit 7".into()),
        pending: 0,
        new: 0,
        plus: false,
        messages: Vec::new(),
    };
    assert_eq!(
        cort::zonein::board_lines(&other, true),
        vec!["board: unavailable (exit 7)".to_string()]
    );
    // The degraded zonein line keeps zero counts (§4).
    let (full, degraded) = cort::zonein::seeded_section_lines(&cort::zonein::SeededRender {
        items: &[],
        from_local: true,
        stamp_ns: Some(stamp_ns()),
        ends: &BTreeMap::new(),
        states: None,
        board: &BoardView::skipped(),
        session: "s1",
        continuing_no_role: false,
        show_snap_none: false,
        uncapped: false,
    });
    assert!(
        full[0].contains("no open background work at zoneout"),
        "{full:?}"
    );
    assert_eq!(
        degraded,
        vec![
            "zonein: finished 0, running 0, quiet 0, open 0, wake-ups 0; board skipped; cort zonein --session s1"
                .to_string()
        ]
    );
}

/// The note section's degraded form (§4): first text with its prefix, the `(+N more; …)`
/// parenthesis only when N > 0.
#[test]
fn note_degraded_form() {
    let (full, degraded) = cort::zonein::render_note_section(Some(&sample_note()), "s1", None);
    assert_eq!(full.len(), 6, "{full:?}"); // header + doing + next + 2 promised + waiting
    assert_eq!(
        degraded,
        vec!["note: doing: building zonein (+4 more; cort zonein --session s1)".to_string()]
    );
    let single = Note {
        doing: Some("only".into()),
        ..Note::default()
    };
    let (_, degraded) = cort::zonein::render_note_section(Some(&single), "s1", None);
    assert_eq!(degraded, vec!["note: doing: only".to_string()]);
    // First text is `doing` when present, else `next`, then promised, then waiting.
    let waiting_only = Note {
        waiting: vec!["the user".into()],
        ..Note::default()
    };
    let (_, degraded) = cort::zonein::render_note_section(Some(&waiting_only), "s1", None);
    assert_eq!(degraded, vec!["note: waiting: the user".to_string()]);
}

/// §5 liveness against real files, at the classifier: a missing file and a symlinked path
/// are both `open` with no check line; the path is the seed's, never re-derived.
#[test]
fn liveness_missing_and_symlinked_outputs_are_open() {
    let f = Fixture::new();
    let real = f.root().join("real.log");
    fs::write(&real, "data").unwrap();
    let link = f.root().join("link.log");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut item = bg_item("t", "background t: work");
    item.zoneout_output_bytes = Some(0);
    item.zoneout_output_mtime_ns = Some(0);
    item.output_path = Some(f.root().join("missing.log").display().to_string());
    assert_eq!(
        cort::zonein::classify(&item, &BTreeMap::new()),
        cort::zonein::ItemState::Open
    );
    item.output_path = Some(link.display().to_string());
    assert_eq!(
        cort::zonein::classify(&item, &BTreeMap::new()),
        cort::zonein::ItemState::Open
    );
}

// ---------------------------------------------------------------------------
// The verb, against the real binary (the sqlite seam, like `zoneout.rs`).
// ---------------------------------------------------------------------------

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    db_path: PathBuf,
}

impl Bin {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("cort-zonein-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        git_origin(&root, "zonein-bin");
        Bin {
            data: root.parent().unwrap().join("data"),
            cache: root.parent().unwrap().join("cache"),
            db_path: root.parent().unwrap().join("wake.db"),
            root,
            _temp: temp,
        }
    }

    fn configure(&self) {
        fs::create_dir_all(&self.data).unwrap();
        fs::write(
            self.data.join("turso-memory.json"),
            json!({"url": "https://example.test", "token": "test"}).to_string(),
        )
        .unwrap();
    }

    fn ledger(&self) -> Ledger {
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(SqliteTransport::open(&self.db_path).unwrap()),
        )
        .unwrap();
        cort::role_store::who_with(&self.root, &ledger).unwrap();
        ledger
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.root.clone(), args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cort"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.parent().unwrap())
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "zonein-test")
            .env("CORT_TEST_WAKE_SQLITE_DB", &self.db_path)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    /// Run the binary with a JSON payload on stdin (the hook shape).
    fn run_stdin(&self, args: &[&str], payload: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(env!("CARGO_BIN_EXE_cort"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.parent().unwrap())
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "zonein-test")
            .env("CORT_TEST_WAKE_SQLITE_DB", &self.db_path)
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Every usage row for `command`, parsed, oldest first.
    fn rows(&self, command: &str) -> Vec<Value> {
        let db = rusqlite::Connection::open(self.cache.join("usage.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT args_summary FROM command_log WHERE command = ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([command], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
            .collect()
    }

    fn write_local(&self, session: &str, seed: &Seed) {
        let mut seed = seed.clone();
        seed_store::write_seed(&self.data, session, &mut seed).unwrap();
    }

    /// A transcript whose last line ends task `b0alpha` as completed.
    fn transcript(&self) -> PathBuf {
        self.transcript_for("b0alpha", "transcript.jsonl")
    }

    /// A transcript whose only line ends `task` as completed.
    fn transcript_for(&self, task: &str, name: &str) -> PathBuf {
        let path = self.root.join(name);
        let line = json!({
            "type": "user",
            "origin": {"kind": "task-notification"},
            "promptSource": "system",
            "message": {"role": "user", "content":
                format!("<task-notification><task-id>{task}</task-id><status>completed</status></task-notification>")},
        });
        fs::write(&path, format!("{line}\n")).unwrap();
        path
    }

    fn stamped_seed(&self) -> Seed {
        Seed {
            items: vec![bg_item("b0alpha", "background b0alpha: build")],
            note: Some(sample_note()),
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: Some(self.transcript().display().to_string()),
            note_cleared_at_ns: None,
        }
    }
}

/// `cort zonein` with no database configured (§12.7): the local file alone (the live scan
/// still runs against the stored transcript path), then the roles line, exit 0.
#[test]
fn zonein_without_a_database_prints_local_and_roles_unavailable() {
    let bin = Bin::new();
    bin.write_local("s1", &bin.stamped_seed());
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["session"], json!("s1"));
    let lines: Vec<&str> = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        lines.iter().any(|l| l.starts_with("note (written ")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"finished completed: background b0alpha: build"),
        "{lines:?}"
    );
    assert_eq!(
        lines.last(),
        Some(&"roles: unavailable (not_configured)"),
        "{lines:?}"
    );
    assert_eq!(payload["counts"]["finished"], json!(1));
    assert_eq!(payload["counts"]["scan_outcome"], json!("ok"));
    assert_eq!(payload["counts"]["board_outcome"], json!("skipped"));
    assert!(
        payload["counts"].get("board_pending").is_none(),
        "{payload}"
    );
    assert!(payload["counts"]["note_age_s"].is_number(), "{payload}");

    // Lean prints the same lines.
    let out = bin.run(&["zonein", "--session", "s1", "-f", "lean"]);
    assert_eq!(out.status.code(), Some(0));
    let lean = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        lean.contains("finished completed: background b0alpha: build"),
        "{lean}"
    );
    assert!(
        lean.trim_end()
            .ends_with("roles: unavailable (not_configured)"),
        "{lean}"
    );
}

/// `cort zonein` against the database with no seed anywhere (§6): `note: none` and the
/// no-seed line, the board part still printed, no scan outcome (§12.11). Read-only: an
/// assigned role stays unclaimed (§12.7).
#[test]
fn zonein_with_no_seed_and_an_assigned_role_claims_nothing() {
    let bin = Bin::new();
    bin.configure();
    let ledger = bin.ledger();
    let host = Identity::new(Some("human"), None, Some("a")).unwrap().host;
    let identity = Identity::new(Some("human"), None, Some("a")).unwrap();
    role_store::assign_with(
        &bin.root,
        "dev",
        &host,
        &identity,
        Some("human"),
        None,
        &ledger,
    )
    .unwrap();
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        payload["lines"],
        json!([
            "note: none",
            "zonein: no seed for this session",
            "board: skipped"
        ])
    );
    let counts = &payload["counts"];
    assert_eq!(counts["note"], json!(0));
    assert_eq!(counts["board_outcome"], json!("skipped"));
    assert!(counts.get("scan_outcome").is_none(), "{counts}");
    assert!(counts.get("note_age_s").is_none(), "{counts}");
    assert!(counts.get("finished").is_none(), "{counts}");
    // Read-only: no lease for s1 landed.
    let project = memory_store::project(&bin.root).unwrap();
    let events = role_store::read_events_with(&ledger, &project).unwrap();
    let cast = cort::role::fold(events, now_ns());
    assert!(
        cast.leases.values().all(|lease| lease.session != "s1"),
        "zonein must not claim: {:?}",
        cast.leases.keys().collect::<Vec<_>>()
    );
}

/// `cort zonein` with a stamped local seed (§6, §12.7): every item lists (no 8 cap), and
/// the live scan thread finishes the stored-path transcript.
#[test]
fn zonein_lists_every_item_through_the_live_scan() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger(); // provision
    let mut seed = bin.stamped_seed();
    seed.items = (0..10)
        .map(|i| bg_item(&format!("t{i}"), &format!("background t{i}: work {i}")))
        .collect();
    seed.items[0].id = "b0alpha".into();
    seed.items[0].text = "background b0alpha: build".into();
    bin.write_local("s1", &seed);
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let joined = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("finished completed: background b0alpha: build"),
        "{joined}"
    );
    assert!(joined.contains("open: background t9: work 9"), "{joined}");
    assert!(!joined.contains("of 10 shown"), "{joined}");
    assert!(!joined.contains("roles: unavailable"), "{joined}");
    assert_eq!(payload["counts"]["finished"], json!(1));
    assert_eq!(payload["counts"]["open"], json!(9));
    assert_eq!(payload["counts"]["scan_outcome"], json!("ok"));
    let _ = Duration::from_millis(1); // the scan bounds live in `zonein` (§6)
}

/// A stamped seed with no transcript path anywhere (§6): the degraded local read still
/// scans, finds no path, and records `scan_outcome: no_path`; the item stays `open`.
#[test]
fn stamped_seed_without_a_transcript_path_scans_no_path() {
    let bin = Bin::new();
    let mut seed = bin.stamped_seed();
    seed.transcript_path = None;
    bin.write_local("s1", &seed);
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let lines: Vec<&str> = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        lines.contains(&"open: background b0alpha: build"),
        "{lines:?}"
    );
    assert_eq!(payload["counts"]["scan_outcome"], json!("no_path"));
    assert_eq!(payload["counts"]["finished"], json!(0));
    assert_eq!(payload["counts"]["open"], json!(1));
}

/// `cort zonein` with a database config that does not parse (§12.7): the read counts as
/// failed, so the local file prints alone and the roles line says `failed`, exit 0.
#[test]
fn zonein_with_a_broken_database_config_prints_local_and_failed() {
    let bin = Bin::new();
    fs::create_dir_all(&bin.data).unwrap();
    fs::write(bin.data.join("turso-memory.json"), "not json{").unwrap();
    bin.write_local("s1", &bin.stamped_seed());
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let lines: Vec<&str> = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        lines.iter().any(|l| l.starts_with("note (written ")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"finished completed: background b0alpha: build"),
        "{lines:?}"
    );
    assert_eq!(
        lines.last(),
        Some(&"roles: unavailable (failed)"),
        "{lines:?}"
    );
    assert_eq!(payload["counts"]["scan_outcome"], json!("ok"));
}

/// `cort zonein` in a directory with no project (§12.7): configured, but the project read
/// says there is none, so the local file prints alone and the roles line says `no_project`.
#[test]
fn zonein_without_a_project_prints_local_and_no_project() {
    let bin = Bin::new();
    bin.configure();
    bin.write_local("s1", &bin.stamped_seed());
    let bare = bin.root.parent().unwrap().join("bare-zonein");
    fs::create_dir(&bare).unwrap();
    let out = bin.run_in(&bare, &["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let lines: Vec<&str> = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        lines.contains(&"finished completed: background b0alpha: build"),
        "{lines:?}"
    );
    assert_eq!(
        lines.last(),
        Some(&"roles: unavailable (no_project)"),
        "{lines:?}"
    );
}

/// `cort zonein` runs no probes (§12.7): a trusted check and a trusted handoff probe, each
/// of which would write a sentinel file if executed, leave both sentinels absent.
#[test]
fn zonein_runs_no_probes() {
    let bin = Bin::new();
    bin.configure();
    let ledger = bin.ledger();
    let host = Identity::new(Some("human"), None, Some("a")).unwrap().host;
    let identity = Identity::new(Some("human"), None, Some("a")).unwrap();
    role_store::assign_with(
        &bin.root,
        "dev",
        &host,
        &identity,
        Some("human"),
        None,
        &ledger,
    )
    .unwrap();
    let check_sentinel = bin.root.join("check-sentinel");
    let check_probe = format!("touch '{}'", check_sentinel.display());
    cort::wake_check_store::add_with(
        &bin.root,
        cort::wake_check_store::AddArgs {
            name: "sentinel-check".into(),
            probe: check_probe.clone(),
            expect: None,
            if_missing: Some("check missing".into()),
            role: None,
            harness: None,
        },
        &ledger,
    )
    .unwrap();
    // s1 holds `dev` (claimed through the hook) and snapped a probe item, so the zonein
    // read builds a continuation handoff carrying that probe.
    let claim_payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "startup",
        "model": "glm-5.3", "cwd": bin.root,
    })
    .to_string();
    let out = bin.run_stdin(&["hook-wake", "--harness", "claude-code"], &claim_payload);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let handoff_sentinel = bin.root.join("handoff-sentinel");
    let handoff_probe = format!("touch '{}'", handoff_sentinel.display());
    cort::handoff_store::snap_with(
        &bin.root,
        cort::handoff_store::SnapArgs {
            role: "dev".into(),
            session: "s1".into(),
            items: vec![cort::handoff::HandoffItem {
                text: "handoff probe work".into(),
                probe: Some(handoff_probe.clone()),
                until: None,
                status: None,
                why: None,
            }],
            harness: None,
        },
        &ledger,
    )
    .unwrap();
    // Both probes are trusted, so only the zonein-only guard keeps them from running.
    let trusted: std::collections::BTreeSet<String> = [&check_probe, &handoff_probe]
        .iter()
        .map(|cmd| cort::probe::Trust::hash(cmd))
        .collect();
    cort::probe::Trust::write(&bin.data, &trusted).unwrap();
    bin.write_local("s1", &bin.stamped_seed());
    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !check_sentinel.exists(),
        "cort zonein must not run the trusted check probe"
    );
    assert!(
        !handoff_sentinel.exists(),
        "cort zonein must not run the trusted handoff probe"
    );
}

/// The hook end to end (§1, §4.1, §6, §7): `hook-wake --harness claude-code` on compact
/// scans the payload's transcript path ahead of the stored one, the brief shows the
/// finished line, and the usage row carries the §7 fields. Without a payload path the
/// stored path is used; resume and codex start no scan (`scan_outcome` absent).
#[test]
fn hook_wake_compact_scans_the_payload_transcript_first() {
    let bin = Bin::new();
    bin.configure();
    let ledger = bin.ledger();
    let host = Identity::new(Some("human"), None, Some("a")).unwrap().host;
    let identity = Identity::new(Some("human"), None, Some("a")).unwrap();
    role_store::assign_with(
        &bin.root,
        "dev",
        &host,
        &identity,
        Some("human"),
        None,
        &ledger,
    )
    .unwrap();
    let stored = bin.transcript_for("b0beta", "stored.jsonl");
    let payload_path = bin.transcript_for("b0alpha", "payload.jsonl");
    let seed = Seed {
        items: vec![
            bg_item("b0alpha", "background b0alpha: build"),
            bg_item("b0beta", "background b0beta: build"),
        ],
        note: Some(sample_note()),
        zoned_out_at_ns: Some(stamp_ns()),
        transcript_path: Some(stored.display().to_string()),
        note_cleared_at_ns: None,
    };
    bin.write_local("s1", &seed);
    let brief_of = |out: &Output| -> String {
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
        printed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let last_row = |bin: &Bin| -> Value { bin.rows("hook-wake").pop().expect("a hook-wake row") };

    // Payload path present: it wins over the stored path, so only b0alpha finished.
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "compact",
        "model": "glm-5.3", "cwd": bin.root,
        "transcript_path": payload_path.display().to_string(),
    })
    .to_string();
    let out = bin.run_stdin(&["hook-wake", "--harness", "claude-code"], &payload);
    let brief = brief_of(&out);
    assert!(
        brief.contains("finished completed: background b0alpha: build"),
        "{brief}"
    );
    assert!(
        brief.contains("open: background b0beta: build"),
        "the stored path's end is not used: {brief}"
    );
    let row = last_row(&bin);
    assert_eq!(row["hook"], "injected", "{row}");
    assert_eq!(row["v"], 1, "{row}");
    assert_eq!(row["harness"], "claude-code", "{row}");
    assert_eq!(row["model"], "glm-5.3", "{row}");
    assert_eq!(row["source"], "compact", "{row}");
    assert_eq!(row["scan_outcome"], json!("ok"), "{row}");
    assert_eq!(row["finished"], json!(1), "{row}");
    assert_eq!(row["running"], json!(0), "{row}");
    assert_eq!(row["quiet"], json!(0), "{row}");
    assert_eq!(row["open"], json!(1), "{row}");
    assert_eq!(row["wakeups"], json!(0), "{row}");
    assert_eq!(row["note"], json!(1), "{row}");
    assert!(row["note_age_s"].is_number(), "{row}");
    assert_eq!(row["board_outcome"], json!("skipped"), "{row}");
    assert!(row.get("board_pending").is_none(), "{row}");

    // No payload path: the stored path is used, so only b0beta finished.
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "compact",
        "model": "glm-5.3", "cwd": bin.root,
    })
    .to_string();
    let out = bin.run_stdin(&["hook-wake", "--harness", "claude-code"], &payload);
    let brief = brief_of(&out);
    assert!(
        brief.contains("finished completed: background b0beta: build"),
        "{brief}"
    );
    assert!(brief.contains("open: background b0alpha: build"), "{brief}");
    let row = last_row(&bin);
    assert_eq!(row["scan_outcome"], json!("ok"), "{row}");
    assert_eq!(row["finished"], json!(1), "{row}");

    // Resume: #19's lines, no zonein view, and no scan ran for the record.
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "resume",
        "model": "glm-5.3", "cwd": bin.root,
        "transcript_path": payload_path.display().to_string(),
    })
    .to_string();
    let out = bin.run_stdin(&["hook-wake", "--harness", "claude-code"], &payload);
    let brief = brief_of(&out);
    assert!(brief.contains("- background b0alpha: build"), "{brief}");
    assert!(!brief.contains("finished completed"), "{brief}");
    let row = last_row(&bin);
    assert_eq!(row["source"], "resume", "{row}");
    assert!(row.get("scan_outcome").is_none(), "{row}");
    assert!(row.get("finished").is_none(), "{row}");

    // Codex on compact: neither the note nor the zonein view, and no scan.
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "compact",
        "model": "glm-5.3", "cwd": bin.root,
        "transcript_path": payload_path.display().to_string(),
    })
    .to_string();
    let out = bin.run_stdin(&["hook-wake", "--harness", "codex"], &payload);
    let brief = brief_of(&out);
    assert!(!brief.contains("finished completed"), "{brief}");
    assert!(!brief.contains("note (written"), "{brief}");
    assert!(!brief.contains("zonein (since"), "{brief}");
    let row = last_row(&bin);
    assert_eq!(row["harness"], "codex", "{row}");
    assert!(row.get("scan_outcome").is_none(), "{row}");
    assert!(row.get("finished").is_none(), "{row}");
}

/// A stamped compact with no items and no note (§4): the stamp suppresses `snap: none`
/// just as a note does -- the zonein view's own no-work line stands instead.
#[test]
fn stamped_compact_suppresses_snap_none_without_items_or_a_note() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.write_seed(
        "s1",
        &Seed {
            items: Vec::new(),
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let result = f.wake(
        "s1",
        Source::Compact,
        None,
        ScanInput::default(),
        BoardView::skipped(),
    );
    let t = text(&result);
    assert!(!t.contains("snap: none"), "{t}");
    assert!(
        t.contains("zonein (since ") && t.contains("no open background work at zoneout"),
        "{t}"
    );
    assert!(t.contains("note: none written before this compact"), "{t}");
}
