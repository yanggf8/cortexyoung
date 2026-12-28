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
use cort::zonein::{
    run_board, BoardEnd, BoardMessage, BoardRun, BoardSlot, BoardView, DispatchView, ScanInput,
    SideReads, BOARD_OUTPUT_CAP,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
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
        let result = wake::run_with_seed_harness(
            &self.ledger,
            self.root(),
            session,
            Source::Startup,
            Some("glm-5.3"),
            Some(role),
            &self.seed_base,
            None,
            SideReads::Provided(ScanInput::default(), BoardView::skipped()),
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
        created_ms: id.parse().unwrap_or(0),
        to_you: false,
        broadcast: false,
    }
}

/// A `BoardView` in the pre-#32 shape (no names, no basis, no dispatch call), for the
/// pure seam.
fn plain_view(
    outcome: &'static str,
    pending: usize,
    new: usize,
    plus: bool,
    messages: Vec<BoardMessage>,
) -> BoardView {
    BoardView {
        outcome,
        reason: None,
        names: Vec::new(),
        basis: "",
        pending,
        new,
        to_you: 0,
        plus,
        already: 0,
        messages,
        conflict: Vec::new(),
        dispatch: DispatchView::skipped(),
        squad: cort::zonein::SquadView::skipped(),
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
            ended: Vec::new(),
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
    // The seam made no call, so the usage row carries no board fields (#32 §4).
    assert!(row.get("board_outcome").is_none(), "{row}");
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
            ended: Vec::new(),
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
            ended: Vec::new(),
            items: vec![bg_item("alpha", "background alpha: build")],
            note: Some(sample_note()),
            zoned_out_at_ns: None,
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let board = plain_view("ok", 3, 2, false, vec![board_msg("ops", "7", true)]);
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
    assert!(
        t.lines()
            .any(|l| l.starts_with("ops #7 ") && l.ends_with(" alice title 7")),
        "{t}"
    );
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
            ended: Vec::new(),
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
            ended: Vec::new(),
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
            ended: Vec::new(),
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
            ended: Vec::new(),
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
            ended: Vec::new(),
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
            ended: Vec::new(),
            items,
            note: None,
            zoned_out_at_ns: Some(stamp_ns()),
            transcript_path: None,
            note_cleared_at_ns: None,
        },
    );
    let board = plain_view(
        "ok",
        3,
        1,
        true,
        vec![board_msg("ops", "7", true), board_msg("ops", "8", false)],
    );
    let result = f.wake("s1", Source::Compact, None, ScanInput::default(), board);
    let t = text(&result);
    // The line carries its local MM-DD HH:MM between the id and the author (#32 §4);
    // only its ends are asserted, so the test stays zone-independent.
    let line7 = t.lines().find(|l| l.starts_with("ops #7 ")).expect("7");
    assert!(line7.ends_with(" alice [new] title 7"), "{t}");
    let line8 = t.lines().find(|l| l.starts_with("ops #8 ")).expect("8");
    assert!(line8.ends_with(" alice title 8"), "{t}");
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
            ended: Vec::new(),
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
/// pure renderer (the brief's full forms are covered through the seams above). The views
/// are name-less, so they keep the pre-#32 total shape; the named shapes are #32's own
/// tests (`tests/board_identity.rs`).
#[test]
fn board_degraded_and_full_shapes() {
    let ok = |pending: usize, new: usize, plus: bool| {
        plain_view("ok", pending, new, plus, vec![board_msg("ops", "7", true)])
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
    let exit3 = plain_view("exit_3", 1, 1, false, vec![board_msg("ops", "9", true)]);
    assert_eq!(
        cort::zonein::board_segment(&exit3, true),
        "board unavailable (exit 3: connection or a board read failed)"
    );
    // Full lines: exit 3 lists its messages, then the unavailable line stands in for the
    // total; empty pending is the total plus the accept-state line.
    let exit3_lines = cort::zonein::board_lines(&exit3, true);
    assert!(exit3_lines[0].starts_with("ops #9 "), "{exit3_lines:?}");
    assert!(
        exit3_lines[0].ends_with(" alice [new] title 9"),
        "{exit3_lines:?}"
    );
    assert_eq!(
        exit3_lines[1],
        "board: unavailable (exit 3: connection or a board read failed)"
    );
    let ok_zero = cort::zonein::board_lines(&ok(0, 0, false), true);
    // No third line: the dispatch part replaced the fixed accept-state line, and this
    // view made no call (#32 part 2 §3).
    assert_eq!(ok_zero.len(), 2, "{ok_zero:?}");
    assert!(ok_zero[0].starts_with("ops #7 "), "{ok_zero:?}");
    assert_eq!(ok_zero[1], "board: 0 pending");
    let ok_lines = cort::zonein::board_lines(&ok(2, 1, false), false);
    assert_eq!(ok_lines.len(), 2, "{ok_lines:?}");
    assert!(ok_lines[0].starts_with("ops #7 "), "{ok_lines:?}");
    assert_eq!(ok_lines[1], "board: 2 pending");
    let other = BoardView {
        outcome: "exit_other",
        reason: Some("exit 7".into()),
        ..plain_view("exit_other", 0, 0, false, Vec::new())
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

/// The board name every process here reads under. Never the host name: a CI runner's can be
/// longer than a board name may be.
const READER: &str = "reader";

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    db_path: PathBuf,
    /// `PATH` for the `cort` runs: the directory holding the fake `aib` first.
    path: std::ffi::OsString,
    /// The fake's knobs (`FAKE_AIB_*`), plus any test hook a case sets.
    envs: Vec<(&'static str, String)>,
    /// What the fake prints; an empty pending list until a test writes its own.
    board_json: PathBuf,
}

/// A directory holding the `fake_aib` test bin under the name `aib`, so no run here ever
/// reaches the real board (§4.2).
fn fake_aib_dir(base: &Path) -> PathBuf {
    let dir = base.join("aib-bin");
    fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_aib"), dir.join("aib")).unwrap();
    dir
}

fn first_on_path(dir: &Path) -> std::ffi::OsString {
    let host = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&host)))
        .unwrap()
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
        let aib_dir = fake_aib_dir(root.parent().unwrap());
        let board_json = root.parent().unwrap().join("board.json");
        fs::write(&board_json, r#"{"name":"t","boards":[]}"#).unwrap();
        Bin {
            path: first_on_path(&aib_dir),
            envs: vec![("FAKE_AIB_JSON", board_json.display().to_string())],
            board_json,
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
            .env("PATH", &self.path)
            .env("AIB_NAME", READER)
            .envs(self.envs.iter().map(|(k, v)| (k, v)))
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
            .env("PATH", &self.path)
            .env("AIB_NAME", READER)
            .envs(self.envs.iter().map(|(k, v)| (k, v)))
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
            ended: Vec::new(),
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
    assert_eq!(payload["counts"]["board_outcome"], json!("ok"));
    assert_eq!(payload["counts"]["board_pending"], json!(0), "{payload}");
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
/// no-seed line naming the seeds directory and the other-root / already-settled
/// possibilities, the board part still printed, no scan outcome (§12.11). Read-only: an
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
    let lines: Vec<&str> = payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert_eq!(lines.first(), Some(&"note: none"), "{lines:?}");
    let host = READER;
    let total = format!("board: 0 pending for {host} (0 to you; AIB_NAME)");
    assert!(lines.contains(&total.as_str()), "{lines:?}");
    // The dispatch state replaces the fixed accept-state line (#32 part 2 §3): the
    // stub answered an empty, complete dispatch list.
    assert_eq!(
        lines.last(),
        Some(&"dispatches: none open or accepted for reader (only marked messages count)"),
        "{lines:?}"
    );
    let no_seed = lines.get(1).copied().unwrap_or_default();
    let seeds_dir = bin.data.join("seeds");
    for needle in [
        "zonein: no local seed for this session under ",
        "another project root",
        "already have been settled when the session ended",
        "compact summary in the session transcript",
    ] {
        assert!(no_seed.contains(needle), "{no_seed}");
    }
    assert!(
        no_seed.contains(&seeds_dir.display().to_string()),
        "{no_seed} (seeds dir {})",
        seeds_dir.display()
    );
    let counts = &payload["counts"];
    assert_eq!(counts["note"], json!(0));
    assert_eq!(counts["board_outcome"], json!("ok"));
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

/// `cort zonein` with no database and no local seed (the degraded path): the lean output
/// carries the same explanatory no-seed line as the JSON lines, naming the resolved
/// seeds directory, and `counts.note` stays 0.
#[test]
fn zonein_lean_no_seed_line_explains_other_root_and_settled() {
    let bin = Bin::new();
    let out = bin.run(&["zonein", "--session", "s1", "-f", "lean"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lean = String::from_utf8_lossy(&out.stdout).into_owned();
    let seeds_dir = bin.data.join("seeds");
    for needle in [
        "note: none",
        "zonein: no local seed for this session under ",
        "another project root",
        "already have been settled when the session ended",
        "compact summary in the session transcript",
        "roles: unavailable (not_configured)",
    ] {
        assert!(lean.contains(needle), "{lean}");
    }
    assert!(
        lean.contains(&seeds_dir.display().to_string()),
        "{lean} (seeds dir {})",
        seeds_dir.display()
    );

    let out = bin.run(&["zonein", "--session", "s1", "-f", "json"]);
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["counts"]["note"], json!(0), "{payload}");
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
                origin: None,
            }],
            harness: None,
        },
        &ledger,
        &cort::handoff::Place::default(),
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
        ended: Vec::new(),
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
    assert_eq!(row["board_outcome"], json!("ok"), "{row}");
    assert_eq!(row["board_pending"], json!(0), "{row}");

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
            ended: Vec::new(),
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

// ---------------------------------------------------------------------------
// The board (#21 §4.2, §12.8, §12.9): the live call against the fake `aib`.
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
    (now_ns() / 1_000_000) as i64
}

fn wire(id: i64, body: &str, created_at: i64) -> Value {
    json!({"id": id, "author": "alice", "body": body, "created_at": created_at})
}

/// Whether `pid` still exists, asked of `kill -0` (works on every unix the fleet runs).
fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// The hanging fake's own child pid: wait for the file, then for the process to be gone
/// within 5 s (§4.2). It would otherwise sleep 60 s.
fn assert_board_child_gone(pidfile: &Path) {
    // An empty or partial file must not read as a dead child: `kill -0 ""` fails too.
    let pid = fs::read_to_string(pidfile).expect("the fake aib ran and recorded its child");
    assert!(
        pid.trim().parse::<u32>().is_ok(),
        "no pid recorded in {pidfile:?}: {pid:?}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while alive(pid.trim()) {
        assert!(
            std::time::Instant::now() < deadline,
            "board child {pid} outlived the call"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Bin {
    fn write_board(&self, boards: Value) {
        fs::write(
            &self.board_json,
            json!({"name": "t", "boards": boards}).to_string(),
        )
        .unwrap();
    }

    /// Make both calls hang, each with a child of its own; returns each child's pid
    /// file. One shared `FAKE_AIB_PIDFILE` would have both children write the same file
    /// and the second writer overwrite the first, leaving one child unverifiable, so
    /// the calls take a pid file each.
    fn hang_board(&mut self) -> (PathBuf, PathBuf) {
        let pending = self.root.parent().unwrap().join("board.pid");
        let dispatch = self.root.parent().unwrap().join("dispatch-board.pid");
        self.envs.push(("FAKE_AIB_HANG", "1".into()));
        self.envs
            .push(("FAKE_AIB_PENDING_PIDFILE", pending.display().to_string()));
        self.envs
            .push(("FAKE_AIB_DISPATCH_PIDFILE", dispatch.display().to_string()));
        (pending, dispatch)
    }

    fn zonein_json(&self) -> Value {
        let out = self.run(&["zonein", "--session", "s1", "-f", "json"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn lines_of(payload: &Value) -> Vec<String> {
    payload["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_string())
        .collect()
}

/// `cort zonein` runs the real call (§6, #32): newest first, `new` after the stamp, five
/// lines, the total over every message, and the §7 counts. The reader resolved to the
/// host name (no `AIB_NAME`, no tmux in the test environment), so the stub was called
/// with `--to <host> --reader <host>` and the total names it (#32 §4).
#[test]
fn zonein_lists_the_board_through_the_live_call() {
    let mut bin = Bin::new();
    bin.write_local("s1", &bin.stamped_seed());
    let argfile = bin.root.parent().unwrap().join("aib-args");
    bin.envs
        .push(("FAKE_AIB_ARGFILE", argfile.display().to_string()));
    let now = now_ms();
    let old = now - 3_600_000;
    bin.write_board(json!([
        {"board": "ops", "receipt": 1, "pending": [
            wire(2, "oldest", old - 5),
            wire(3, "older", old - 4),
            wire(4, "old", old - 3),
            wire(5, "To: t\nfresh one", now - 2_000),
        ]},
        {"board": "dev", "receipt": null, "pending": [
            wire(1, "freshest", now - 1_000),
            wire(2, "older still", old - 6),
        ]},
    ]));
    let host = READER;
    let payload = bin.zonein_json();
    let lines = lines_of(&payload);
    let board: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("ops #") || l.starts_with("dev #") || l.starts_with("board:"))
        .collect();
    // Each message line carries its local MM-DD HH:MM between id and author, so only its
    // head and tail are asserted.
    assert_eq!(board.len(), 6, "{lines:?}");
    for (line, (head, tail)) in board.iter().zip([
        ("dev #1 ", " alice [new] freshest"),
        ("ops #5 ", " alice [new] fresh one"),
        ("ops #4 ", " alice old"),
        ("ops #3 ", " alice older"),
        ("ops #2 ", " alice oldest"),
    ]) {
        assert!(line.starts_with(head), "{line}");
        assert!(line.ends_with(tail), "{line}");
    }
    assert_eq!(
        board[5],
        format!("board: 6+ pending for {host} (0 to you, 2 new; AIB_NAME)"),
        "{lines:?}"
    );
    assert_eq!(payload["counts"]["board_outcome"], json!("ok"));
    assert_eq!(payload["counts"]["board_pending"], json!(6));
    assert_eq!(payload["counts"]["board_new"], json!(2));
    // Both verbs ran, exactly once each, with the same resolved identity (#32 part 2
    // §2): their records land in either order, and the dispatch part read the stub's
    // built-in empty answer, so the total above says none open or accepted.
    let calls = fake_calls(&argfile);
    assert_eq!(
        sorted_calls(&calls),
        both_calls(host),
        "never `--to-me`, and both calls under the same names"
    );
    assert!(
        lines
            .iter()
            .any(|l| l
                == "dispatches: none open or accepted for reader (only marked messages count)"),
        "{lines:?}"
    );
}

/// The fake `aib`'s recorded calls, one record per invocation (#32 review item 14).
fn fake_calls(argfile: &Path) -> Vec<String> {
    fs::read_to_string(argfile)
        .unwrap_or_default()
        .split("\n\n")
        .filter(|record| !record.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// Both calls' records in a fixed order for comparison (#32 part 2 §2, §5): `pending`
/// and `dispatch list` run at the same time, so their records land in either order.
/// Both carry the same `--to` list and its first name as `--reader` (one identity).
fn both_calls(to: &str) -> Vec<String> {
    let reader = to.split(',').next().unwrap_or_default();
    let mut calls = vec![
        format!("pending\n--all-boards\n--to\n{to}\n--reader\n{reader}\n--json"),
        format!("dispatch\nlist\n--all-boards\n--to\n{to}\n--reader\n{reader}\n--json"),
    ];
    calls.sort();
    calls
}

/// [`both_calls`] for a set of recorded calls: sorted, so either spawn order compares
/// equal.
fn sorted_calls(calls: &[String]) -> Vec<String> {
    let mut sorted = calls.to_vec();
    sorted.sort();
    sorted
}

/// No `aib` on `PATH` (§4.2): one line, and the counts left out.
#[test]
fn zonein_without_aib_says_no_aib() {
    let mut bin = Bin::new();
    bin.write_local("s1", &bin.stamped_seed());
    // A PATH holding git alone.
    let only_git = bin.root.parent().unwrap().join("only-git");
    fs::create_dir(&only_git).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git on PATH");
    std::os::unix::fs::symlink(git, only_git.join("git")).unwrap();
    bin.path = only_git.into_os_string();
    let payload = bin.zonein_json();
    let host = READER;
    let line = format!(
        "board: unavailable (no aib); pending unknown, check: aib pending --all-boards --to {host} --reader {host}"
    );
    assert!(lines_of(&payload).contains(&line), "{payload}");
    assert_eq!(payload["counts"]["board_outcome"], json!("no_aib"));
    assert!(
        payload["counts"].get("board_pending").is_none(),
        "{payload}"
    );
}

/// Exercise real child exits as well as the pure BoardRun seam. Failure counts must be
/// absent, while exit 3 counts all partial messages and substitutes its unavailable line.
#[test]
fn live_board_exit_and_json_failures_have_the_spec_lines_and_counts() {
    for (code, body, outcome, line, pending) in [
        (
            2,
            "",
            "exit_2",
            "board: unavailable (exit 2: no AIB_NAME, or an aib without pending)",
            None,
        ),
        (
            3,
            "",
            "exit_3",
            "board: unavailable (exit 3: connection or a board read failed)",
            Some(0),
        ),
        (7, "", "exit_other", "board: unavailable (exit 7)", None),
        (
            0,
            "garbage",
            "bad_json",
            "board: unavailable (bad json)",
            None,
        ),
        (
            3,
            r#"{"boards":[{"board":"ops","receipt":null,"pending":[{"id":1,"author":"a","body":"partial","created_at":1}]}]}"#,
            "exit_3",
            "board: unavailable (exit 3: connection or a board read failed)",
            Some(1),
        ),
    ] {
        let mut bin = Bin::new();
        bin.envs.push(("FAKE_AIB_EXIT", code.to_string()));
        fs::write(&bin.board_json, body).unwrap();
        let payload = bin.zonein_json();
        let lines = lines_of(&payload);
        // Every failure line names the manual command with the resolved identity's
        // validated names (#32 §4): a fixed AIB_NAME, as a CI host name may be no valid name.
        let host = READER;
        let with_check = format!(
            "{line}; pending unknown, check: aib pending --all-boards --to {host} --reader {host}"
        );
        assert!(lines.contains(&with_check), "{payload}");
        assert_eq!(payload["counts"]["board_outcome"], json!(outcome));
        match pending {
            Some(n) => {
                assert_eq!(payload["counts"]["board_pending"], json!(n));
                assert_eq!(payload["counts"]["board_new"], json!(0));
            }
            None => {
                assert!(
                    payload["counts"].get("board_pending").is_none(),
                    "{payload}"
                );
                assert!(payload["counts"].get("board_new").is_none(), "{payload}");
            }
        }
        if pending == Some(1) {
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with("ops #1 ") && line.ends_with(" a partial")),
                "{payload}"
            );
            // The unavailable line stands in for the total; no other `board:` line exists
            // (the check clause inside it is not a total).
            assert!(
                !lines
                    .iter()
                    .any(|line| line.starts_with("board:")
                        && !line.starts_with("board: unavailable")),
                "{payload}"
            );
        }
    }
}

/// A hanging fake and its child obey the configured bound and leave no live group.
#[test]
fn zonein_kills_a_hanging_board_at_its_bound() {
    let mut bin = Bin::new();
    bin.write_local("s1", &bin.stamped_seed());
    let (board_pidfile, dispatch_pidfile) = bin.hang_board();
    bin.envs
        .push(("CORT_ZONEIN_BOARD_TIMEOUT_MS", "1500".into()));
    let started = std::time::Instant::now();
    let payload = bin.zonein_json();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(8),
        "{elapsed:?}"
    );
    let host = READER;
    let line = format!(
        "board: unavailable (timeout); pending unknown, check: aib pending --all-boards --to {host} --reader {host}"
    );
    assert!(lines_of(&payload).contains(&line), "{payload}");
    assert_eq!(payload["counts"]["board_outcome"], json!("timeout"));
    assert!(payload["counts"].get("board_new").is_none(), "{payload}");
    // Both stalled children are gone, each verified by its own pid file.
    assert_board_child_gone(&board_pidfile);
    assert_board_child_gone(&dispatch_pidfile);
}

fn compact_payload(bin: &Bin, source: &str) -> String {
    json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": source,
        "model": "glm-5.3", "cwd": bin.root,
    })
    .to_string()
}

/// The hook's compact brief carries the board and its usage row the §7 fields (#32 §4:
/// the total names the reader, here the host fallback).
#[test]
fn hook_wake_compact_carries_the_board() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    bin.write_board(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(9, "Re #7\nTo: t\nagreed", now_ms() - 1_000),
    ]}]));
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "compact"),
    );
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let brief = printed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        brief
            .lines()
            .any(|l| l.starts_with("ops #9 ") && l.ends_with(" alice [new] Re #7 agreed")),
        "{brief}"
    );
    let host = READER;
    assert!(
        brief.contains(&format!(
            "board: 1 pending for {host} (0 to you, 1 new; AIB_NAME)"
        )),
        "{brief}"
    );
    let row = bin.rows("hook-wake").pop().unwrap();
    assert_eq!(row["board_outcome"], json!("ok"), "{row}");
    assert_eq!(row["board_pending"], json!(1), "{row}");
    assert_eq!(row["board_new"], json!(1), "{row}");
    assert!(!row.to_string().contains("agreed"), "{row}");
}

/// Every source and every harness starts the board call (#32 §3) with the resolved
/// identity's `--to`/`--reader` and no other verb; a headless run starts none, on compact
/// and on startup alike (a dispatched worker cannot read its owner's mail).
#[test]
fn hook_wake_calls_the_board_for_every_source_and_harness_but_not_headless() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let argfile = bin.root.parent().unwrap().join("aib-args");
    bin.envs
        .push(("FAKE_AIB_ARGFILE", argfile.display().to_string()));
    let host = READER;
    for (harness, source) in [
        ("claude-code", "startup"),
        ("claude-code", "resume"),
        ("claude-code", "clear"),
        ("claude-code", "compact"),
        ("codex", "compact"),
        ("kimi", "compact"),
    ] {
        let _ = fs::remove_file(&argfile);
        let out = bin.run_stdin(
            &["hook-wake", "--harness", harness],
            &compact_payload(&bin, source),
        );
        assert_eq!(out.status.code(), Some(0), "{harness} {source}");
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(printed.contains("board: 0 pending"), "{harness} {source}");
        // Both verbs, exactly once each, with the same resolved identity (#32 part 2
        // §2, §5); no other verb.
        assert_eq!(
            sorted_calls(&fake_calls(&argfile)),
            both_calls(host),
            "{harness} {source}"
        );
    }
    // Headless: no call at all. Compact prints `board: skipped` for every harness;
    // every other source prints nothing.
    for (harness, source, expect_line) in [
        ("claude-code", "compact", true),
        ("claude-code", "startup", false),
        ("codex", "compact", true),
    ] {
        let _ = fs::remove_file(&argfile);
        let bin_headless = Bin {
            envs: bin
                .envs
                .iter()
                .cloned()
                .chain([("CLAUDE_CODE_ENTRYPOINT", "sdk-test".to_string())])
                .collect(),
            ..Bin::new()
        };
        bin_headless.configure();
        bin_headless.ledger();
        bin_headless.write_local("s1", &bin.stamped_seed());
        let out = bin_headless.run_stdin(
            &["hook-wake", "--harness", harness],
            &compact_payload(&bin_headless, source),
        );
        assert_eq!(out.status.code(), Some(0), "headless {harness} {source}");
        let printed = String::from_utf8_lossy(&out.stdout);
        if expect_line {
            assert!(
                printed.contains("board: skipped"),
                "headless {harness} {source}"
            );
        } else {
            assert!(!printed.contains("board"), "headless {harness} {source}");
        }
        assert!(
            fake_calls(&argfile).is_empty(),
            "headless {harness} {source} called the board"
        );
    }
}

/// The watchdog kills the board group before it ends the process (§4.2). The board's own bound
/// always ends earlier, so the board thread is held past the watchdog here: nothing else is left
/// to kill the group.
#[cfg(debug_assertions)]
#[test]
fn hook_wake_watchdog_kills_the_board_group() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let (board_pidfile, dispatch_pidfile) = bin.hang_board();
    bin.envs.push(("CORT_TEST_WAKE_WATCHDOG_MS", "2600".into()));
    bin.envs
        .push(("CORT_TEST_WAKE_POST_DELAY_MS", "6000".into()));
    bin.envs.push(("CORT_TEST_BOARD_HOLD_MS", "5000".into()));
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "compact"),
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "the watchdog prints nothing");
    let row = bin.rows("hook-wake").pop().unwrap();
    assert_eq!(row["hook"], json!("watchdog"), "{row}");
    // Both calls' children are gone, each verified by its own pid file.
    assert_board_child_gone(&board_pidfile);
    assert_board_child_gone(&dispatch_pidfile);
}

/// A hook that returns early -- the main read fails after the board call started -- still
/// kills the group on its way out (§4.2's guard).
#[cfg(debug_assertions)]
#[test]
fn hook_wake_early_error_kills_the_board_group() {
    let mut bin = Bin::new();
    bin.configure();
    // A table of the wrong shape: provisioning leaves it, the role read then fails.
    rusqlite::Connection::open(&bin.db_path)
        .unwrap()
        .execute_batch("CREATE TABLE project_roles (wrong TEXT)")
        .unwrap();
    bin.write_local("s1", &bin.stamped_seed());
    let (board_pidfile, dispatch_pidfile) = bin.hang_board();
    // Hold the read long enough for the fake to start and record its child.
    bin.envs
        .push(("CORT_TEST_WAKE_POST_DELAY_MS", "700".into()));
    let started = std::time::Instant::now();
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "compact"),
    );
    assert_eq!(out.status.code(), Some(0));
    let row = bin.rows("hook-wake").pop().unwrap();
    assert_ne!(row["hook"], json!("injected"), "the read must fail: {row}");
    assert_ne!(row["hook"], json!("watchdog"), "{row}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    // Both calls' children are gone on the way out, each verified by its own pid file.
    assert_board_child_gone(&board_pidfile);
    assert_board_child_gone(&dispatch_pidfile);
}

// --- the pure reading of one `aib pending` run ---------------------------------

fn exited(code: i32, stdout: &str) -> BoardRun {
    BoardRun {
        end: BoardEnd::Exited(code),
        stdout: stdout.as_bytes().to_vec(),
        overflowed: false,
    }
}

fn pending_json(boards: Value) -> String {
    json!({"name": "t", "boards": boards}).to_string()
}

fn full_board(run: &BoardRun, stamp: Option<i64>) -> Vec<String> {
    cort::zonein::board_lines(
        &cort::zonein::board_view(run, stamp, &[], ""),
        stamp.is_some(),
    )
}

#[test]
fn board_json_is_deduplicated_sorted_by_time_and_marked_new() {
    // The stamp falls exactly on 5000 ms: only a later message is new.
    let stamp = 5_000 * 1_000_000;
    let run = exited(
        0,
        &pending_json(json!([
            {"board": "a", "receipt": 1, "pending": [
                wire(90, "high id, old", 1_000),
                wire(2, "on the stamp", 5_000),
                wire(3, "just after", 5_001),
                wire(3, "just after", 5_001),
            ]},
            // The same id on another board is another message.
            {"board": "b", "receipt": 1, "pending": [wire(3, "newest", 9_000)]},
        ])),
    );
    let view = cort::zonein::board_view(&run, Some(stamp), &[], "");
    assert_eq!((view.outcome, view.pending, view.new), ("ok", 4, 2));
    let lines = full_board(&run, Some(stamp));
    // Each message line carries its local MM-DD HH:MM between id and author (#32 §4);
    // its board+id head and its tail are asserted, so the test stays zone-independent.
    assert_eq!(lines.len(), 5, "{lines:?}");
    for (line, (head, tail)) in lines[..4].iter().zip([
        ("b #3", "alice [new] newest"),
        ("a #3", "alice [new] just after"),
        ("a #2", "alice on the stamp"),
        ("a #90", "alice high id, old"),
    ]) {
        assert!(line.starts_with(&format!("{head} ")), "{line}");
        assert!(line.ends_with(tail), "{line} vs {tail}");
    }
    assert_eq!(lines[4], "board: 4 pending (2 new)");
    // The total is the last line: no fixed accept-state line follows it any more (#32
    // part 2 replaced that with the dispatch part, and this view made no call).
    assert_eq!(
        cort::zonein::board_segment(&view, true),
        "board 4 pending (2 new)"
    );
}

#[test]
fn board_titles_follow_the_aib_rule() {
    let long = "中".repeat(40); // 120 bytes: 80 falls inside the 27th character.
    let bodies = [
        "\n  \nTo: a,b\nfirst real line\nsecond",
        "TO: x\ntO: y\n\nshouted header",
        "Re #12\nTo: x\n\n  the answer  \nmore",
        "Re #12 inline\nnot joined",
        "To: x\n\n   \n",
        long.as_str(),
    ];
    let wanted = [
        "first real line".to_string(),
        "shouted header".to_string(),
        "Re #12 the answer".to_string(),
        "Re #12 inline".to_string(),
        "(no title)".to_string(),
        "中".repeat(26),
    ];
    for (body, wanted) in bodies.iter().zip(wanted) {
        let run = exited(
            0,
            &pending_json(json!([{"board": "a", "receipt": 1, "pending": [wire(1, body, 1)]}])),
        );
        let view = cort::zonein::board_view(&run, None, &[], "");
        assert_eq!(view.messages[0].title, wanted, "{body:?}");
    }
}

#[test]
fn board_json_rejects_wrong_message_field_types() {
    for (field, value) in [
        ("id", json!("1")),
        ("created_at", json!(null)),
        ("author", json!(7)),
        ("body", json!([])),
    ] {
        let mut message = wire(1, "title", 1);
        message[field] = value;
        let run = exited(
            0,
            &pending_json(json!([
                {"board":"ops", "receipt":1, "pending":[message]}
            ])),
        );
        assert_eq!(
            cort::zonein::board_view(&run, None, &[], "").outcome,
            "bad_json",
            "{field}"
        );
    }
}

#[test]
fn board_text_is_cleaned_and_only_five_lines_list() {
    let pending: Vec<Value> = (1..=7)
        .map(|i| {
            json!({"id": i, "author": "ev\u{1b}il\nauthor", "body": "ti\u{2028}tle\u{7}",
                   "created_at": i})
        })
        .collect();
    let run = exited(
        0,
        &pending_json(json!([{"board": "o\nps", "receipt": 1, "pending": pending}])),
    );
    let lines = full_board(&run, None);
    assert_eq!(lines.len(), 6, "{lines:?}");
    assert!(lines[0].starts_with("o ps #7 "), "{lines:?}");
    assert!(lines[0].ends_with(" ev il author ti tle "), "{lines:?}");
    assert_eq!(lines[5], "board: 7 pending");
}

#[test]
fn a_null_receipt_marks_the_total_and_nothing_pending_reads_zero() {
    let stamp = Some(1);
    let run = exited(
        0,
        &pending_json(json!([
            {"board": "a", "receipt": 4, "pending": [wire(1, "t", 5)]},
            {"board": "b", "receipt": null, "pending": []},
        ])),
    );
    let lines = full_board(&run, stamp);
    // The total is the last line now: the fixed accept-state line it preceded is gone
    // (#32 part 2 replaced it with the dispatch part, and this view made no call).
    assert_eq!(lines[lines.len() - 1], "board: 1+ pending (1 new)");
    assert_eq!(
        cort::zonein::board_segment(&cort::zonein::board_view(&run, stamp, &[], ""), true),
        "board 1+ pending (1 new)"
    );
    assert_eq!(
        cort::zonein::board_segment(&cort::zonein::board_view(&run, None, &[], ""), false),
        "board 1+ pending"
    );
    // A complete read with nothing pending reads `0 pending` (#32 §4) -- but an
    // incomplete one never does: it says what was not checked. Name-less views have
    // no name to name.
    let run = exited(0, &pending_json(json!([])));
    let lines = full_board(&run, stamp);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0], "board: 0 pending");
    assert_eq!(
        cort::zonein::board_segment(&cort::zonein::board_view(&run, stamp, &[], ""), true),
        "board 0 pending"
    );
    let run = exited(
        0,
        &pending_json(json!([{"board": "b", "receipt": null, "pending": []}])),
    );
    let lines = full_board(&run, stamp);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0], "board: none found, older messages not checked");
    assert_eq!(
        cort::zonein::board_segment(&cort::zonein::board_view(&run, stamp, &[], ""), true),
        "board none found, older messages not checked"
    );
    // With a name, the none-found line names it.
    let view = cort::zonein::board_view(&run, None, &["cortred".to_string()], "AIB_NAME");
    assert_eq!(
        cort::zonein::board_lines(&view, false)[0],
        "board: none found for cortred, older messages not checked"
    );
}

#[test]
fn board_failure_lines_and_counts() {
    let ok_json = pending_json(json!([{"board": "a", "receipt": 1, "pending": [wire(1, "t", 5)]}]));
    let end = |end: BoardEnd| BoardRun {
        end,
        stdout: Vec::new(),
        overflowed: false,
    };
    let overflowed = BoardRun {
        overflowed: true,
        ..exited(0, &ok_json)
    };
    for (run, outcome, line) in [
        (
            end(BoardEnd::NoAib),
            "no_aib",
            "board: unavailable (no aib)",
        ),
        (
            exited(2, &ok_json),
            "exit_2",
            "board: unavailable (exit 2: no AIB_NAME, or an aib without pending)",
        ),
        (
            end(BoardEnd::TimedOut),
            "timeout",
            "board: unavailable (timeout)",
        ),
        (
            exited(1, &ok_json),
            "exit_other",
            "board: unavailable (exit 1)",
        ),
        (
            exited(137, ""),
            "exit_other",
            "board: unavailable (exit 137)",
        ),
        (exited(0, ""), "bad_json", "board: unavailable (bad json)"),
        (
            exited(0, "not json"),
            "bad_json",
            "board: unavailable (bad json)",
        ),
        (
            exited(0, r#"{"name":"t"}"#),
            "bad_json",
            "board: unavailable (bad json)",
        ),
        (
            exited(
                0,
                r#"{"boards":[{"board":"a","pending":[{"author":"x"}]}]}"#,
            ),
            "bad_json",
            "board: unavailable (bad json)",
        ),
        (
            exited(3, "garbage"),
            "bad_json",
            "board: unavailable (bad json)",
        ),
        (overflowed, "bad_json", "board: unavailable (bad json)"),
    ] {
        let view = cort::zonein::board_view(&run, Some(1), &[], "");
        assert_eq!(view.outcome, outcome, "{run:?}");
        assert_eq!(
            cort::zonein::board_lines(&view, true),
            vec![line],
            "{run:?}"
        );
        let counts = cort::zonein::build_counts(None, None, None, &view, None, 0);
        assert_eq!(counts.board_pending, None, "{run:?}");
        assert_eq!(counts.board_new, None, "{run:?}");
    }
}

#[test]
fn exit_3_lists_the_partial_messages_without_a_total() {
    let line = "board: unavailable (exit 3: connection or a board read failed)";
    let pending: Vec<Value> = (1..=7).map(|i| wire(i, "t", i)).collect();
    let partial = exited(
        3,
        &pending_json(json!([{"board": "a", "receipt": 1, "pending": pending}])),
    );
    let lines = full_board(&partial, Some(0));
    assert_eq!(lines.len(), 6, "{lines:?}");
    assert!(lines[0].starts_with("a #7 "), "{lines:?}");
    assert!(lines[0].ends_with(" alice [new] t"), "{lines:?}");
    assert_eq!(lines[5], line);
    for (run, count) in [(partial, 7), (exited(3, ""), 0), (exited(3, "\n"), 0)] {
        let view = cort::zonein::board_view(&run, Some(0), &[], "");
        assert_eq!(view.outcome, "exit_3", "{run:?}");
        let counts = cort::zonein::build_counts(None, None, None, &view, None, 0);
        assert_eq!(counts.board_pending, Some(count), "{run:?}");
        assert_eq!(counts.board_new, Some(count), "{run:?}");
    }
    assert_eq!(full_board(&exited(3, ""), Some(0)), vec![line]);
}

// --- the pure reading of one `aib dispatch list` run (#32 part 2) --------------

/// The `aib dispatch list --json` answer shape (§1) with the given rows.
fn dispatch_json(dispatches: Value) -> String {
    json!({
        "to": ["cortred"], "reader": "cortred", "truncated": false,
        "dispatches": dispatches,
    })
    .to_string()
}

/// One dispatch row as the live answer gives it (§1), with the fields a line needs.
/// `at` sets both `accepted_at` and `marked_at`: each line reads the one its state
/// sorts by.
fn drow(board: &str, id: i64, state: &str, assignee: Option<&str>, at: i64) -> Value {
    json!({
        "board": board, "id": id, "for": null, "mode": "one", "to": ["tools"],
        "state": state, "author": "ainews@nuc11i5", "title": format!("title {id}"),
        "created_at": 0, "read": true, "no_receipt": false, "marked_by": "ainews",
        "marked_at": at, "assignee": assignee, "verified": false, "accepted_at": at,
        "done_at": null, "evidence": null, "cancelled_by": null,
        "cancelled_at": null, "updated_at": 0,
    })
}

/// The dispatch part of one answer, as the brief prints it (§3): through a board view
/// whose mail part holds no messages, so the board's own total line is the only line
/// before the dispatch lines. `names` are the mail view's names -- the same identity.
fn dispatch_lines_of(dispatch: DispatchView, names: &[&str]) -> Vec<String> {
    let board = BoardView {
        outcome: "ok",
        names: names.iter().map(|name| name.to_string()).collect(),
        basis: cort::board_identity::BASIS_AIB_NAME,
        dispatch,
        ..plain_view("ok", 0, 0, false, Vec::new())
    };
    let lines = cort::zonein::board_lines(&board, false);
    lines.into_iter().skip(1).collect()
}

/// One rendered line's local `MM-DD`, `HH:MM` and tail after `head`, so the tests stay
/// zone-independent.
fn line_time_tail(line: &str, head: &str) -> (String, String, String) {
    let rest = line.strip_prefix(head).expect("the line's head");
    let mut parts = rest.splitn(3, ' ');
    let date = parts.next().expect("MM-DD").to_string();
    let time = parts.next().expect("HH:MM").to_string();
    let tail = parts.next().expect("the tail onward").to_string();
    (date, time, tail)
}

/// A row is *yours* when it is `accepted` with our assignee (case-insensitive) or it
/// is `open`; an accepted row of another name or no assignee is counted, never listed
/// (§3). `done` is excluded without marking the answer incomplete.
#[test]
fn dispatch_rows_split_by_state_and_assignee_case_insensitively() {
    let run = exited(
        0,
        &dispatch_json(json!([
            drow("claude-code", 1, "open", None, 0),
            drow("claude-code", 2, "accepted", Some("CORTRED"), 100),
            drow("claude-code", 3, "accepted", Some("ccnuc"), 200),
            drow("claude-code", 4, "accepted", None, 300),
            drow("claude-code", 5, "done", Some("cortred"), 400),
        ])),
    );
    let view = cort::zonein::dispatch_view(&run, &["cortred".to_string()]);
    assert_eq!(view.outcome, "ok");
    assert_eq!((view.accepted_by_you, view.open, view.by_others), (1, 1, 2));
    assert!(!view.plus, "{view:?}");
    // Accepted by you first, then open (§3), each line in its own shape: the acceptor
    // before the line's local MM-DD HH:MM, the author after `open since`.
    let lines = dispatch_lines_of(view, &["cortred"]);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[0].starts_with("claude-code #2 accepted by CORTRED "),
        "{lines:?}"
    );
    let (date, time, tail) = line_time_tail(&lines[0], "claude-code #2 accepted by CORTRED ");
    assert_eq!(date.len(), 5, "{lines:?}");
    // The time part carries the colon that joins it to the title (`08:00:`).
    assert_eq!(time.len(), 6, "{lines:?}");
    assert!(time.ends_with(':'), "{lines:?}");
    assert!(date.ends_with(|c: char| c.is_ascii_digit()), "{lines:?}");
    assert_eq!(tail, "title 2", "{lines:?}");
    assert!(
        lines[1].starts_with("claude-code #1 open since "),
        "{lines:?}"
    );
    let (date, time, tail) = line_time_tail(&lines[1], "claude-code #1 open since ");
    assert_eq!((date.len(), time.len()), (5, 5), "{lines:?}");
    assert_eq!(tail, "from ainews@nuc11i5: title 1", "{lines:?}");
    assert_eq!(
        lines[2],
        "dispatches: 1 accepted by you, 1 open, 2 taken by others; read one: aib show <board> <id>",
        "{lines:?}"
    );
}

/// At most 5 lines: accepted by you first, then open, oldest first in each (§3). The
/// rows beyond the cap stay counted, never listed.
#[test]
fn dispatch_lines_order_accepted_first_oldest_first_and_cap_at_five() {
    let run = exited(
        0,
        &dispatch_json(json!([
            drow("claude-code", 11, "accepted", Some("cortred"), 300),
            drow("claude-code", 12, "accepted", Some("cortred"), 100),
            drow("claude-code", 13, "accepted", Some("cortred"), 200),
            drow("claude-code", 14, "accepted", Some("cortred"), 400),
            drow("claude-code", 21, "open", None, 150),
            drow("claude-code", 22, "open", None, 50),
            drow("claude-code", 23, "open", None, 20),
        ])),
    );
    let view = cort::zonein::dispatch_view(&run, &["cortred".to_string()]);
    assert_eq!((view.accepted_by_you, view.open), (4, 3));
    let lines = dispatch_lines_of(view, &["cortred"]);
    // The listed lines: the 4 accepted rows oldest first, then the oldest open one.
    let ids: Vec<&str> = lines[..5]
        .iter()
        .map(|line| line.split(' ').nth(1).expect("#id"))
        .collect();
    assert_eq!(ids, ["#12", "#13", "#11", "#14", "#23"], "{lines:?}");
    assert_eq!(lines.len(), 6, "{lines:?}"); // 5 lines + the total
    assert_eq!(
        lines[5],
        "dispatches: 4 accepted by you, 3 open, 0 taken by others; read one: aib show <board> <id>",
        "{lines:?}"
    );
}

/// Rows of one message for several of our names (`each`) are one line when their
/// states agree (§3): the merged line takes the oldest time, every acceptor and the
/// first row's title; disagreeing rows keep their own lines.
#[test]
fn each_rows_of_one_message_merge_when_their_states_agree() {
    let run = exited(
        0,
        &dispatch_json(json!([
            drow("claude-code", 10527, "accepted", Some("cortred"), 900),
            drow("claude-code", 10527, "accepted", Some("cort"), 800),
            drow("claude-code", 10528, "open", None, 300),
            drow("claude-code", 10528, "accepted", Some("cortred"), 900),
            drow("claude-code", 10530, "open", None, 500),
            drow("claude-code", 10530, "open", None, 300),
        ])),
    );
    let view = cort::zonein::dispatch_view(&run, &["cortred", "cort"].map(String::from));
    assert_eq!((view.accepted_by_you, view.open, view.by_others), (3, 3, 0));
    let lines = dispatch_lines_of(view, &["cortred", "cort"]);
    assert_eq!(lines.len(), 5, "{lines:?}"); // 4 lines + the total
                                             // The merged accepted line: every acceptor, the oldest time, the first title.
    assert!(
        lines[0].starts_with("claude-code #10527 accepted by cortred,cort "),
        "{lines:?}"
    );
    assert!(lines[0].ends_with(": title 10527"), "{lines:?}");
    // Disagreeing rows of one message keep their own lines, accepted first.
    assert!(
        lines[1].starts_with("claude-code #10528 accepted by cortred "),
        "{lines:?}"
    );
    assert!(
        lines[2].starts_with("claude-code #10528 open since ")
            && lines[2].contains(" from ainews@nuc11i5: "),
        "{lines:?}"
    );
    // The merged open line: one line for two rows, at the oldest of their times.
    assert!(
        lines[3].starts_with("claude-code #10530 open since ")
            && lines[3].ends_with(": title 10530"),
        "{lines:?}"
    );
    assert_eq!(
        lines[4],
        "dispatches: 3 accepted by you, 3 open, 0 taken by others; read one: aib show <board> <id>",
        "{lines:?}"
    );
}

/// Both dedup rules (§3): a message listed as a dispatch is not also listed as unread
/// mail (the mail total still counts it), and a dispatch row already named in an item
/// this brief displays keeps its line without the title, ending `(item above)`.
#[test]
fn dispatch_dedup_rules_drop_the_mail_line_and_keep_the_named_row() {
    let dispatch = cort::zonein::dispatch_view(
        &exited(
            0,
            &dispatch_json(json!([
                drow("ops", 1, "open", None, 100),
                drow("ops", 42, "accepted", Some("cortred"), 200),
            ])),
        ),
        &["cortred".to_string()],
    );
    // Mail for the same message: listed by `pending`, suppressed here (§3).
    let mail = plain_view(
        "ok",
        2,
        0,
        false,
        vec![board_msg("ops", "1", false), board_msg("ops", "2", false)],
    );
    let mut board = BoardView {
        names: vec!["cortred".to_string()],
        basis: cort::board_identity::BASIS_AIB_NAME,
        dispatch,
        ..mail
    };
    cort::zonein::mark_already_listed(&mut board, &[]);
    cort::zonein::mark_dispatch_listed(&mut board);
    cort::zonein::mark_dispatch_named_in_items(
        &mut board.dispatch,
        &["dispatch ops #42 done by nuc".to_string()],
    );
    let lines = cort::zonein::board_lines(&board, false);
    // The mail listing drops ops #1 (a listed dispatch row) but keeps ops #2; the
    // total still counts both (#32 part 2 §3).
    assert!(lines.iter().any(|l| l.starts_with("ops #2 ")), "{lines:?}");
    // The mail line for ops #1 is gone (its shape names the author); the dispatch row's
    // own line is what stays (`open since`, §3's shape).
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("ops #1 ") && l.contains(" alice title 1")),
        "a message listed as a dispatch is not also listed as unread mail: {lines:?}"
    );
    assert_eq!(
        lines.iter().find(|l| l.starts_with("board: ")).cloned(),
        Some("board: 2 pending for cortred (0 to you; AIB_NAME)".to_string()),
        "{lines:?}"
    );
    // The named dispatch row keeps its line without the title, ending `(item above)`.
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("ops #42 accepted by cortred ") && l.ends_with(" (item above)")),
        "{lines:?}"
    );
    // The unnamed open row keeps its title.
    assert!(
        lines.iter().any(|l| l.starts_with("ops #1 open since ")),
        "{lines:?}"
    );
}

/// The zero and truncated totals (§3): zero says `none open or accepted`, names joined;
/// `truncated: true` gains `+` on every number, and an incomplete read with nothing
/// found says `none found ... more not checked`, never a zero.
#[test]
fn dispatch_zero_and_truncated_totals() {
    // A complete read of nothing.
    let empty = exited(0, &dispatch_json(json!([])));
    let view = cort::zonein::dispatch_view(&empty, &["cortred", "cort"].map(String::from));
    assert_eq!(view.outcome, "ok");
    let lines = dispatch_lines_of(view, &["cortred", "cort"]);
    assert_eq!(
        lines,
        vec![
            "dispatches: none open or accepted for cortred,cort (only marked messages count)"
                .to_string()
        ],
        "{lines:?}"
    );
    // Name-less: the names clause is dropped.
    let view = cort::zonein::dispatch_view(&empty, &[]);
    assert_eq!(
        dispatch_lines_of(view, &[]),
        vec!["dispatches: none open or accepted (only marked messages count)".to_string()]
    );
    // An incomplete read with nothing found never says `0`.
    let truncated_empty = exited(0, r#"{"truncated":true,"dispatches":[]}"#);
    let view = cort::zonein::dispatch_view(&truncated_empty, &["cortred".to_string()]);
    assert!(view.plus, "{view:?}");
    assert_eq!(
        dispatch_lines_of(view, &["cortred"]),
        vec!["dispatches: none found for cortred, more not checked".to_string()]
    );
    // Truncated with rows found: every number gains `+`.
    let truncated = exited(
        0,
        r#"{"truncated":true,"dispatches":[
            {"board":"claude-code","id":1,"state":"open","title":"a"},
            {"board":"claude-code","id":2,"state":"accepted","assignee":"cortred","title":"b"},
            {"board":"claude-code","id":3,"state":"accepted","assignee":"ccnuc","title":"c"}
        ]}"#,
    );
    let view = cort::zonein::dispatch_view(&truncated, &["cortred".to_string()]);
    assert_eq!((view.accepted_by_you, view.open, view.by_others), (1, 1, 1));
    assert!(view.plus, "{view:?}");
    let lines = dispatch_lines_of(view, &["cortred"]);
    assert!(
        lines.contains(
            &"dispatches: 1+ accepted by you, 1+ open, 1+ taken by others; read one: aib show <board> <id>".to_string()
        ),
        "{lines:?}"
    );
    // The degraded one-line form rides after the board segment (§3).
    let view = cort::zonein::dispatch_view(&truncated, &["cortred".to_string()]);
    let board = BoardView {
        names: vec!["cortred".to_string()],
        basis: cort::board_identity::BASIS_AIB_NAME,
        dispatch: view,
        ..plain_view("ok", 3, 0, false, Vec::new())
    };
    assert_eq!(
        cort::zonein::board_segment(&board, false),
        "board 3 pending for cortred (0 to you; AIB_NAME) · dispatches 1+ accepted by you, 1+ open"
    );
}

/// Each unknown reason (§3): one line, naming the manual command with validated names
/// only -- never zero, never "none".
#[test]
fn dispatch_unknown_reasons_name_the_manual_command() {
    let body = dispatch_json(json!([drow("claude-code", 1, "open", None, 1)]));
    let run = |end: BoardEnd| BoardRun {
        end,
        stdout: body.as_bytes().to_vec(),
        overflowed: false,
    };
    let cases = [
        (
            run(BoardEnd::TimedOut),
            "dispatches: unknown (timeout), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            run(BoardEnd::NoAib),
            "dispatches: unknown (aib missing), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            run(BoardEnd::Exited(2)),
            "dispatches: unknown (aib too old), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            run(BoardEnd::Exited(4)),
            "dispatches: unknown (board server too old), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            run(BoardEnd::Exited(3)),
            "dispatches: unknown (connection failed), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            run(BoardEnd::Exited(7)),
            "dispatches: unknown (bad answer), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
        (
            BoardRun {
                end: BoardEnd::Exited(0),
                stdout: b"not json".to_vec(),
                overflowed: false,
            },
            "dispatches: unknown (bad answer), check: aib dispatch list --all-boards --to cortred,teamx --reader cortred",
        ),
    ];
    let names = ["cortred".to_string(), "teamx".to_string()];
    for (run, wanted) in cases {
        let view = cort::zonein::dispatch_view(&run, &names);
        assert_ne!(view.outcome, "ok", "{run:?}");
        assert_eq!(
            dispatch_lines_of(view, &["cortred", "teamx"]),
            vec![wanted.to_string()],
            "{run:?}"
        );
    }
    // No valid names: no manual command, only the reason.
    let view = cort::zonein::dispatch_view(&run(BoardEnd::TimedOut), &["bad name!".to_string()]);
    assert_eq!(
        dispatch_lines_of(view, &["bad name!"]),
        vec!["dispatches: unknown (timeout)".to_string()]
    );
}

/// A cancelled run is a call that started and whose answer was cut off at the join
/// deadline (#32 part 2 §2): it reads as its own `unknown (timeout)`, never as a
/// skipped part -- a call that ran must not look like no dispatches. No-call cases
/// travel as `DispatchAnswer::None` / `Settled`, never as runs. The mail view's
/// identical arm reads the same: a started call cut off is an unavailable line, not
/// `board: skipped`.
#[test]
fn a_cancelled_call_reads_as_timeout_never_as_no_call() {
    let cancelled = BoardRun {
        end: BoardEnd::Cancelled,
        stdout: Vec::new(),
        overflowed: false,
    };
    let view = cort::zonein::dispatch_view(&cancelled, &["cortred".to_string()]);
    assert_eq!(view.outcome, "timeout", "{view:?}");
    assert_eq!(
        dispatch_lines_of(view, &["cortred"]),
        vec![
            "dispatches: unknown (timeout), check: aib dispatch list --all-boards --to cortred --reader cortred"
                .to_string()
        ]
    );
    let view = cort::zonein::board_view(
        &cancelled,
        None,
        &["cortred".to_string()],
        cort::board_identity::BASIS_AIB_NAME,
    );
    assert_eq!(view.outcome, "timeout", "{view:?}");
    assert_eq!(
        cort::zonein::board_lines(&view, false),
        vec![
            "board: unavailable (timeout); pending unknown, check: aib pending --all-boards --to cortred --reader cortred"
                .to_string()
        ]
    );
}

/// A row with a missing or unknown field its line needs (board, id, state) makes the
/// answer incomplete (`+`), never a smaller total; unknown extra fields are ignored,
/// and a missing author or title defaults (`(no title)`), not `bad answer` (§3).
#[test]
fn dispatch_rows_with_missing_fields_mark_the_answer_incomplete() {
    let run = exited(
        0,
        &json!({"to": [], "reader": "cortred", "truncated": false, "dispatches": [
            drow("claude-code", 1, "open", None, 0),
            {"id": 2, "state": "open", "title": "no board"},
            {"board": "claude-code", "state": "open", "title": "no id"},
            {"board": "claude-code", "id": 4, "title": "no state"},
            {"board": "claude-code", "id": "5", "state": "open", "title": "string id"},
            {"board": "claude-code", "id": 6, "state": "paused", "title": "unknown state"},
            drow("claude-code", 7, "cancelled", Some("cortred"), 0),
            {"board": "claude-code", "id": 8, "state": "open",
             "extra": "an unknown extra field"},
        ]})
        .to_string(),
    );
    let view = cort::zonein::dispatch_view(&run, &["cortred".to_string()]);
    assert_eq!(view.outcome, "ok");
    // Only the two whole rows count: board+id+state present and `open`/`cancelled` known
    // (the cancelled one excluded, `done` likewise, without `+`).
    assert_eq!((view.accepted_by_you, view.open, view.by_others), (0, 2, 0));
    assert!(view.plus, "an unreadable row marks the answer incomplete");
    let lines = dispatch_lines_of(view, &["cortred"]);
    // The two open rows list; the missing author defaults to empty, the title to
    // `(no title)`, and the unknown extra field is ignored.
    assert!(
        lines.iter().any(
            |l| l.starts_with("claude-code #8 open since ") && l.ends_with("from : (no title)")
        ),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("claude-code #1 open since ") && l.ends_with(": title 1")),
        "{lines:?}"
    );
    assert_eq!(
        lines.last(),
        Some(&"dispatches: 0+ accepted by you, 2+ open, 0+ taken by others; read one: aib show <board> <id>".to_string()),
        "{lines:?}"
    );
}

/// Hostile text is cleaned (§3): control characters and the two Unicode line
/// separators in board, title, author and assignee become spaces. The *match* keeps
/// its raw text (a hostile assignee is not ours); only what prints is cleaned.
#[test]
fn dispatch_text_is_cleaned() {
    let run = exited(
        0,
        &json!({"truncated": false, "dispatches": [
            {"board": "cla\u{1b}ude-code", "id": 9, "state": "accepted",
             "assignee": "CORTRED", "accepted_at": 0, "title": "ti\u{2028}tle\u{7}"},
            {"board": "claude-code", "id": 10, "state": "open", "marked_at": 0,
             "author": "ai\u{7}news@nuc11i5", "title": "t"},
        ]})
        .to_string(),
    );
    let view = cort::zonein::dispatch_view(&run, &["cortred".to_string()]);
    let lines = dispatch_lines_of(view, &["cortred"]);
    assert_eq!(lines.len(), 3, "{lines:?}");
    // The accepted line: the board name and title cleaned; the acceptor keeps its
    // case (only the match is case-insensitive).
    let head = "cla ude-code #9 accepted by CORTRED ";
    assert!(lines[0].starts_with(head), "{lines:?}");
    let (date, time, tail) = line_time_tail(&lines[0], head);
    assert_eq!(date.len(), 5, "{lines:?}");
    assert_eq!(time.len(), 6, "{lines:?}");
    assert!(time.ends_with(':'), "{lines:?}");
    assert_eq!(tail, "ti tle ", "{lines:?}");
    // The open line: the author cleaned between `from` and the colon.
    assert!(
        lines[1].starts_with("claude-code #10 open since "),
        "{lines:?}"
    );
    let (date, time, tail) = line_time_tail(&lines[1], "claude-code #10 open since ");
    assert_eq!((date.len(), time.len()), (5, 5), "{lines:?}");
    assert_eq!(tail, "from ai news@nuc11i5: t", "{lines:?}");
}

// --- the child process: its own slot, never the process-wide one ----------------

fn fake_command(envs: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake_aib"));
    command
        .args(["pending", "--all-boards", "--to-me", "--json"])
        .env_clear()
        .envs(envs.iter().copied());
    command
}

#[test]
fn board_timeout_configuration_and_remaining_budget() {
    use cort::zonein::board_timeout;
    let ample = Duration::from_secs(60);
    for raw in [
        None,
        Some("bad"),
        Some("-1"),
        Some("18446744073709551616"),
        Some("0"),
    ] {
        assert_eq!(board_timeout(raw, ample), Some(Duration::from_secs(4)));
    }
    assert_eq!(
        board_timeout(Some("250"), ample),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        board_timeout(Some("18446744073709551615"), ample),
        Some(Duration::from_secs(10))
    );
    assert_eq!(
        board_timeout(Some("9000"), Duration::from_millis(2310)),
        Some(Duration::from_millis(300))
    );
    for left in [
        Duration::ZERO,
        Duration::from_millis(2010),
        Duration::from_millis(2109),
    ] {
        assert_eq!(board_timeout(None, left), None);
    }
}

#[test]
fn zonein_accepts_a_board_slower_than_two_seconds() {
    let mut bin = Bin::new();
    bin.envs.push(("FAKE_AIB_DELAY_MS", "2800".into()));
    let started = std::time::Instant::now();
    let payload = bin.zonein_json();
    assert!(started.elapsed() >= Duration::from_millis(2800));
    assert_eq!(payload["counts"]["board_outcome"], "ok", "{payload}");
}

#[cfg(debug_assertions)]
#[test]
fn hook_wake_spent_board_budget_starts_no_call() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let (board_pidfile, dispatch_pidfile) = bin.hang_board();
    // At 2.1 s the watchdog has less than cleanup + brief reserve left.
    bin.envs.push(("CORT_TEST_WAKE_WATCHDOG_MS", "2100".into()));
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "compact"),
    );
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(
        printed.contains("board: unavailable (timeout)"),
        "{printed}"
    );
    assert!(
        !board_pidfile.exists() && !dispatch_pidfile.exists(),
        "a nearly spent budget must not start aib"
    );
}

#[test]
fn board_wait_stays_parallel_to_startup_checks() {
    let mut bin = Bin::new();
    bin.configure();
    let ledger = bin.ledger();
    let marker = bin.root.join("probe-started");
    let probe = format!("touch '{}'", marker.display());
    cort::wake_check_store::add_with(
        &bin.root,
        cort::wake_check_store::AddArgs {
            name: "parallel-check".into(),
            probe: probe.clone(),
            expect: None,
            if_missing: None,
            role: None,
            harness: None,
        },
        &ledger,
    )
    .unwrap();
    cort::probe::Trust::write(
        &bin.data,
        &[cort::probe::Trust::hash(&probe)].into_iter().collect(),
    )
    .unwrap();
    bin.envs.push(("FAKE_AIB_DELAY_MS", "3500".into()));
    let started = SystemTime::now();
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "compact"),
    );
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(printed.contains("board: 0 pending"), "{printed}");
    let probe_at = fs::metadata(marker).unwrap().modified().unwrap();
    assert!(
        probe_at.duration_since(started).unwrap_or_default() < Duration::from_secs(3),
        "probe waited for board"
    );
}

fn hanging_command(pidfile: &Path) -> Command {
    fake_command(&[
        ("FAKE_AIB_HANG", "1"),
        ("FAKE_AIB_PIDFILE", pidfile.to_str().unwrap()),
    ])
}

fn wait_for_pidfile(pidfile: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(pidfile).map_or(true, |pid| pid.is_empty()) {
        assert!(std::time::Instant::now() < deadline, "the fake never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_board_run_reads_stdout_and_clears_the_slot() {
    let temp = tempfile::tempdir().unwrap();
    let json_file = temp.path().join("b.json");
    fs::write(&json_file, "{\"boards\":[]}").unwrap();
    let slot = Mutex::new(BoardSlot::default());
    let run = run_board(
        fake_command(&[
            ("FAKE_AIB_JSON", json_file.to_str().unwrap()),
            ("FAKE_AIB_EXIT", "3"),
        ]),
        &slot,
        Duration::from_secs(10),
    );
    assert_eq!(run.end, BoardEnd::Exited(3), "{run:?}");
    assert_eq!(run.stdout, b"{\"boards\":[]}");
    assert!(!run.overflowed);
    assert_eq!(
        slot.lock().unwrap().pgid,
        None,
        "a reaped group is not kept"
    );

    let missing = run_board(
        Command::new(temp.path().join("no-such-aib")),
        &slot,
        Duration::from_secs(1),
    );
    assert_eq!(missing.end, BoardEnd::NoAib, "{missing:?}");
}

#[test]
fn a_board_run_past_its_bound_kills_the_group() {
    let temp = tempfile::tempdir().unwrap();
    let pidfile = temp.path().join("pid");
    let slot = Mutex::new(BoardSlot::default());
    let started = std::time::Instant::now();
    let run = run_board(hanging_command(&pidfile), &slot, Duration::from_millis(700));
    assert_eq!(run.end, BoardEnd::TimedOut, "{run:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(slot.lock().unwrap().pgid, None);
    assert_board_child_gone(&pidfile);
}

#[test]
fn cancelling_a_running_board_call_kills_its_group() {
    let temp = tempfile::tempdir().unwrap();
    let pidfile = temp.path().join("pid");
    let slot = Arc::new(Mutex::new(BoardSlot::default()));
    let theirs = Arc::clone(&slot);
    let command = hanging_command(&pidfile);
    let runner = std::thread::spawn(move || run_board(command, &theirs, Duration::from_secs(30)));
    wait_for_pidfile(&pidfile);
    let started = std::time::Instant::now();
    // What the guard and the watchdog both do.
    cort::zonein::cancel_board(&slot);
    assert_eq!(slot.lock().unwrap().pgid, None);
    assert_board_child_gone(&pidfile);
    runner.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_cancelled_slot_never_spawns() {
    let temp = tempfile::tempdir().unwrap();
    let pidfile = temp.path().join("pid");
    let slot = Mutex::new(BoardSlot::default());
    cort::zonein::cancel_board(&slot);
    let run = run_board(hanging_command(&pidfile), &slot, Duration::from_millis(700));
    assert_eq!(run.end, BoardEnd::Cancelled, "{run:?}");
    assert!(!pidfile.exists());
}

#[test]
fn board_output_over_the_cap_is_bad_json_even_when_it_parses() {
    let temp = tempfile::tempdir().unwrap();
    let json_file = temp.path().join("b.json");
    let head = r#"{"boards":[]}"#;
    for (len, over) in [(BOARD_OUTPUT_CAP, false), (BOARD_OUTPUT_CAP + 1, true)] {
        // Valid JSON padded with whitespace: what is kept parses either way.
        fs::write(
            &json_file,
            format!("{head}{}", " ".repeat(len - head.len())),
        )
        .unwrap();
        let run = run_board(
            fake_command(&[("FAKE_AIB_JSON", json_file.to_str().unwrap())]),
            &Mutex::new(BoardSlot::default()),
            Duration::from_secs(20),
        );
        assert_eq!(run.end, BoardEnd::Exited(0), "{:?}", run.end);
        assert_eq!(run.stdout.len(), BOARD_OUTPUT_CAP);
        assert_eq!(run.overflowed, over, "{len}");
        let view = cort::zonein::board_view(&run, None, &[], "");
        assert_eq!(view.outcome, if over { "bad_json" } else { "ok" });
    }
}

/// A wrapper that exits leaving its client behind (`aib` runs `llm4cc`): nothing of its
/// group outlives the call.
#[test]
fn a_board_child_left_behind_by_the_leader_is_swept() {
    let temp = tempfile::tempdir().unwrap();
    let pidfile = temp.path().join("pid");
    let command = fake_command(&[
        ("FAKE_AIB_LEAVE_CHILD", "1"),
        ("FAKE_AIB_PIDFILE", pidfile.to_str().unwrap()),
    ]);
    let run = run_board(
        command,
        &Mutex::new(BoardSlot::default()),
        Duration::from_secs(10),
    );
    assert_eq!(run.end, BoardEnd::Exited(0), "{run:?}");
    assert_board_child_gone(&pidfile);
}

// --- the dispatch call, beside the pending one (#32 part 2 §5, process level) ----

impl Bin {
    /// The `hook-wake` brief a run printed.
    fn brief_of(out: &Output) -> String {
        let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
        printed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Give the stub a dispatch answer (`FAKE_AIB_DISPATCH_JSON`): a complete list of
    /// the given rows, so a test drives the dispatch part alone.
    fn set_dispatch_json(&mut self, dispatches: Value) {
        let path = self.root.parent().unwrap().join("dispatch.json");
        fs::write(
            &path,
            json!({"truncated": false, "dispatches": dispatches}).to_string(),
        )
        .unwrap();
        self.envs
            .push(("FAKE_AIB_DISPATCH_JSON", path.display().to_string()));
    }
}

/// One call failing leaves the other's lines (#32 part 2 §2, §5): the dispatch call
/// exits 3 (a connection or server failure for it alone), the mail call answers.
#[test]
fn a_failing_dispatch_call_leaves_the_mail_lines() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    bin.envs.push(("FAKE_AIB_DISPATCH_EXIT", "3".into()));
    bin.write_board(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(9, "To: reader\nhello", now_ms() - 1_000),
    ]}]));
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "startup"),
    );
    assert_eq!(out.status.code(), Some(0));
    let brief = Bin::brief_of(&out);
    assert!(
        brief
            .lines()
            .any(|l| l.starts_with("ops #9 ") && l.ends_with(" alice [to you] hello")),
        "{brief}"
    );
    assert!(
        brief.contains("board: 1 pending for reader (1 to you; AIB_NAME)"),
        "{brief}"
    );
    // The dispatch part failed on its own, with its own unknown line (#32 part 2 §3).
    assert!(
        brief.contains(
            "dispatches: unknown (connection failed), check: aib dispatch list --all-boards --to reader --reader reader"
        ),
        "{brief}"
    );
    let row = bin.rows("hook-wake").pop().unwrap();
    assert_eq!(row["dispatch_outcome"], json!("exit_3"), "{row}");
    assert!(row.get("dispatch_open").is_none(), "{row}");
    assert!(row.get("dispatch_accepted").is_none(), "{row}");
    assert_eq!(row["board_outcome"], json!("ok"), "{row}");
    assert_eq!(row["board_pending"], json!(1), "{row}");
}

/// The other direction (#32 part 2 §2, §5): the mail call exits 3, the dispatch call
/// answers -- the mail part's unavailable line stands in for its total, and the
/// dispatch lines and total still print.
#[test]
fn a_failing_mail_call_leaves_the_dispatch_lines() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    bin.envs.push(("FAKE_AIB_PENDING_EXIT", "3".into()));
    bin.set_dispatch_json(json!([drow(
        "claude-code",
        10527,
        "accepted",
        Some("reader"),
        now_ms() - 1_000
    ),]));
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "startup"),
    );
    assert_eq!(out.status.code(), Some(0));
    let brief = Bin::brief_of(&out);
    assert!(
        brief.contains(
            "board: unavailable (exit 3: connection or a board read failed); pending unknown, check: aib pending --all-boards --to reader --reader reader"
        ),
        "{brief}"
    );
    assert!(
        brief
            .lines()
            .any(|l| l.starts_with("claude-code #10527 accepted by reader ")),
        "{brief}"
    );
    assert!(
        brief.contains(
            "dispatches: 1 accepted by you, 0 open, 0 taken by others; read one: aib show <board> <id>"
        ),
        "{brief}"
    );
    let row = bin.rows("hook-wake").pop().unwrap();
    assert_eq!(row["board_outcome"], json!("exit_3"), "{row}");
    assert_eq!(row["dispatch_outcome"], json!("ok"), "{row}");
    assert_eq!(row["dispatch_open"], json!(0), "{row}");
    assert_eq!(row["dispatch_accepted"], json!(1), "{row}");
}

/// A stalled dispatch child obeys the same bound and leaves no live group (#32 part 2
/// §2, §5), while the mail call answers.
#[test]
fn a_stalled_dispatch_call_is_bounded_and_its_child_dies() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let pidfile = bin.root.parent().unwrap().join("dispatch-board.pid");
    bin.envs.push(("FAKE_AIB_DISPATCH_HANG", "1".into()));
    bin.envs
        .push(("FAKE_AIB_DISPATCH_PIDFILE", pidfile.display().to_string()));
    bin.envs
        .push(("CORT_ZONEIN_BOARD_TIMEOUT_MS", "1500".into()));
    let started = std::time::Instant::now();
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &compact_payload(&bin, "startup"),
    );
    assert_eq!(out.status.code(), Some(0));
    let brief = Bin::brief_of(&out);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(12),
        "{elapsed:?}"
    );
    // The mail call answered; the dispatch call's unknown line stands alone.
    assert!(
        brief.contains("board: 0 pending for reader (0 to you; AIB_NAME)"),
        "{brief}"
    );
    assert!(
        brief.contains(
            "dispatches: unknown (timeout), check: aib dispatch list --all-boards --to reader --reader reader"
        ),
        "{brief}"
    );
    assert_board_child_gone(&pidfile);
}

/// The two calls run at the same time (#32 part 2 §2, §5): the fake answers each call
/// only once **both** have started (its rendezvous), so a sequential implementation --
/// one child completing before the other spawns -- would wait for a partner that never
/// starts, be killed at the board bound, and print `unknown (timeout)` instead of the
/// rows below. The rendezvous wait (the fake's own bound) is longer than the board bound
/// but answers late rather than hanging, so a broken run still ends in the unknown
/// lines, never a hang.
#[test]
fn the_two_board_calls_run_at_the_same_time() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let rendezvous = bin.root.parent().unwrap().join("rendezvous");
    fs::create_dir(&rendezvous).unwrap();
    bin.envs
        .push(("FAKE_AIB_RENDEZVOUS", rendezvous.display().to_string()));
    // The fake waits longer than the board bound, so a sequence is killed rather than
    // answered late; both leave a loaded CI runner room to start two processes.
    bin.envs
        .push(("FAKE_AIB_RENDEZVOUS_WAIT_MS", "12000".into()));
    bin.envs
        .push(("CORT_ZONEIN_BOARD_TIMEOUT_MS", "8000".into()));
    bin.write_board(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(9, "To: reader\nhello", now_ms()),
    ]}]));
    bin.set_dispatch_json(json!([drow(
        "claude-code",
        10527,
        "accepted",
        Some("reader"),
        now_ms()
    ),]));
    let payload = bin.zonein_json();
    // Both children started and each saw the other's marker: two markers exist.
    let markers = fs::read_dir(&rendezvous).unwrap().count();
    assert_eq!(markers, 2, "both calls started and rendezvoused");
    let lines = lines_of(&payload);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("ops #9 ") && l.ends_with(" alice [to you] [new] hello")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("claude-code #10527 accepted by reader ")),
        "a sequence would have been killed at the bound waiting for a partner: {lines:?}"
    );
    assert_eq!(
        payload["counts"]["dispatch_outcome"],
        json!("ok"),
        "{payload}"
    );
    assert_eq!(payload["counts"]["dispatch_open"], json!(0), "{payload}");
    assert_eq!(
        payload["counts"]["dispatch_accepted"],
        json!(1),
        "{payload}"
    );
}

/// The issue scenarios (#32 part 2 §5): a dispatch read but not accepted shows as
/// open, one accepted still shows, and a finished one is gone.
#[test]
fn dispatch_issue_scenarios_show_open_and_accepted_and_drop_done() {
    let mut bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.write_local("s1", &bin.stamped_seed());
    let now = now_ms();
    bin.set_dispatch_json(json!([
        drow("claude-code", 10530, "open", None, now - 60_000),
        drow(
            "claude-code",
            10527,
            "accepted",
            Some("reader"),
            now - 120_000
        ),
        drow("claude-code", 10528, "done", Some("reader"), now),
    ]));
    let payload = bin.zonein_json();
    let lines = lines_of(&payload);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("claude-code #10527 accepted by reader ")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("claude-code #10530 open since ")
                && l.contains(" from ainews@nuc11i5: ")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("10528")),
        "a done dispatch is gone: {lines:?}"
    );
    assert!(
        lines.contains(
            &"dispatches: 1 accepted by you, 1 open, 0 taken by others; read one: aib show <board> <id>".to_string()
        ),
        "{lines:?}"
    );
}

/// The same names show the same rows on any machine (#32 part 2 §5): two runs under
/// the same `AIB_NAME`, a different machine id each, read the same dispatch rows and
/// call the same `--to`/`--reader`.
#[test]
fn the_same_board_names_show_the_same_dispatch_rows() {
    let dispatch_rows = json!([
        drow(
            "claude-code",
            10527,
            "accepted",
            Some("cortred"),
            now_ms() - 1_000
        ),
        drow("claude-code", 10530, "open", None, now_ms() - 2_000),
    ]);
    let mut runs: Vec<Vec<String>> = Vec::new();
    for machine in ["machine-a", "machine-b"] {
        let mut bin = Bin::new();
        bin.configure();
        bin.ledger();
        bin.write_local("s1", &bin.stamped_seed());
        bin.set_dispatch_json(dispatch_rows.clone());
        // A later duplicate env wins in `Command`: this `AIB_NAME` and machine id
        // replace the ones `Bin::run_stdin` sets.
        bin.envs.push(("AIB_NAME", "cortred".into()));
        bin.envs.push(("CORT_MACHINE_ID", machine.to_string()));
        let argfile = bin
            .root
            .parent()
            .unwrap()
            .join(format!("aib-args-{machine}"));
        bin.envs
            .push(("FAKE_AIB_ARGFILE", argfile.display().to_string()));
        let payload = bin.zonein_json();
        let lines = lines_of(&payload);
        let pick: Vec<String> = lines
            .into_iter()
            .filter(|l| l.starts_with("claude-code #") || l.starts_with("dispatches: "))
            .collect();
        // Both verbs, with the same names (either order: they run at the same time).
        let calls = sorted_calls(&fake_calls(&argfile));
        assert_eq!(calls, both_calls("cortred"), "{machine}: {calls:?}");
        runs.push(pick);
    }
    assert_eq!(runs[0], runs[1], "the same names, the same rows");
}
