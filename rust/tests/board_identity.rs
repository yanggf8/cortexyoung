//! The board reader's identity and its call (#32 part 1, spec
//! `docs/superpowers/specs/2026-12-17-wake-board-identity-design.md`): the §2 table row by
//! row, both cell shapes, the §4 reading (ordering, `To:` parsing, dedup, zero with and
//! without an incomplete read, every failure) and the §5 process tests with a stub `aib`
//! and a stub `tmux` on `PATH` — never the real ones, never a shared service. The host
//! name comes from `cort::measure::host_name()`, never `/proc`, so macOS runs these too.

use cort::board_identity::{
    resolve, valid_name, BoardConflict, CacheRow, Identity, ResolveInputs, BASIS_AIB_NAME,
    BASIS_CLAUDECAT, BASIS_HOST, BASIS_TMUX,
};
use cort::zonein::{board_lines, board_segment, board_view, mark_already_listed, BoardMessage};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

// ---------------------------------------------------------------------------
// §2: the resolver, row by row (pure).
// ---------------------------------------------------------------------------

fn row(session: &str, window: Option<&str>, project: Option<&str>, dir: Option<&str>) -> CacheRow {
    CacheRow {
        session: Some(session.to_string()),
        window: window.map(str::to_string),
        project_id: project.map(str::to_string),
        dir: dir.map(str::to_string),
        env: None,
        group: None,
        aliases: None,
    }
}

fn inputs(aib_name: Option<&str>, tmux: Option<&str>, rows: Vec<CacheRow>) -> ResolveInputs {
    ResolveInputs {
        aib_name: aib_name.map(str::to_string),
        tmux_target: tmux.map(str::to_string),
        host: "host9".to_string(),
        project_id: Some("project-a".to_string()),
        rows,
    }
}

fn names_of(identity: &Identity) -> (&[String], &'static str) {
    match identity {
        Identity::Names { names, basis } => (names, basis),
        Identity::Conflict(_) | Identity::NoName => panic!("expected names, got {identity:?}"),
    }
}

/// Row 1: a matched row's dir resolves to another project.
#[test]
fn row1_a_matched_row_of_another_project_conflicts() {
    let identity = resolve(&inputs(
        None,
        Some("cortred:main"),
        vec![row(
            "cortred",
            Some("main"),
            Some("project-b"),
            Some("/repo/b"),
        )],
    ));
    let Identity::Conflict(candidates) = identity else {
        panic!("expected a conflict, got {identity:?}")
    };
    assert_eq!(
        candidates,
        vec![BoardConflict {
            name: "cortred".to_string(),
            source: BASIS_CLAUDECAT.to_string(),
            dir: "/repo/b".to_string(),
        }]
    );
}

/// Row 2: matched rows giving more than one distinct name list.
#[test]
fn row2_two_matched_rows_with_different_name_lists_conflict() {
    let mut first = row("cortred", Some("main"), Some("project-a"), Some("/repo/a"));
    first.group = Some("teamx".to_string());
    let second = row("cortred", Some("main"), Some("project-a"), Some("/repo/a"));
    let identity = resolve(&inputs(None, Some("cortred:main"), vec![first, second]));
    assert!(matches!(identity, Identity::Conflict(_)), "{identity:?}");
}

/// Row 3: `AIB_NAME` set, a matched row, and their first names differ.
#[test]
fn row3_aib_name_disagreeing_with_the_row_conflicts() {
    let identity = resolve(&inputs(
        Some("alice"),
        Some("cortred:main"),
        vec![row(
            "cortred",
            Some("main"),
            Some("project-a"),
            Some("/repo/a"),
        )],
    ));
    let Identity::Conflict(candidates) = identity else {
        panic!("expected a conflict, got {identity:?}")
    };
    // Both sides are named: the row first, the env claim last.
    assert_eq!(candidates.len(), 2, "{candidates:?}");
    assert_eq!(candidates[0].name, "cortred");
    assert_eq!(candidates[1].name, "alice");
    assert_eq!(candidates[1].source, BASIS_AIB_NAME);
    // The same first name is no conflict: the env wins as row 4.
    let identity = resolve(&inputs(
        Some("cortred"),
        Some("cortred:main"),
        vec![row(
            "cortred",
            Some("main"),
            Some("project-a"),
            Some("/repo/a"),
        )],
    ));
    let (names, basis) = names_of(&identity);
    assert_eq!(
        (names, basis),
        (&["cortred".to_string()][..], BASIS_AIB_NAME)
    );
}

/// Row 4: `AIB_NAME` set -- its names, basis `AIB_NAME`.
#[test]
fn row4_aib_name_alone_names_the_reader() {
    for (raw, wanted) in [("cortred", vec!["cortred"]), ("a,b", vec!["a", "b"])] {
        let identity = resolve(&inputs(Some(raw), None, Vec::new()));
        let (names, basis) = names_of(&identity);
        assert_eq!(names, &wanted[..], "{raw}");
        assert_eq!(basis, BASIS_AIB_NAME);
    }
}

/// Row 5: a matched row of this project -- its names, basis `claudecat registration`.
#[test]
fn row5_a_matched_row_names_the_reader() {
    let mut matched = row("cortred", Some("main"), Some("project-a"), Some("/repo/a"));
    matched.group = Some("teamx".to_string());
    matched.aliases = Some("al1, al2".to_string());
    let identity = resolve(&inputs(None, Some("cortred:main"), vec![matched]));
    let (names, basis) = names_of(&identity);
    assert_eq!(names, &["cortred", "teamx", "al1", "al2"][..]);
    assert_eq!(basis, BASIS_CLAUDECAT);
    // The row's exported AIB_NAME replaces the session name (claudecat's
    // `exported_aib_name`), and invalid names are dropped.
    let mut exported = row("cortred", Some("main"), Some("project-a"), Some("/repo/a"));
    exported.env = Some("nuc".to_string());
    let identity = resolve(&inputs(None, Some("cortred:main"), vec![exported]));
    let (names, _) = names_of(&identity);
    assert_eq!(names, &["nuc".to_string()]);
    let mut invalid = row(
        "bad name!",
        Some("main"),
        Some("project-a"),
        Some("/repo/a"),
    );
    invalid.group = Some("also bad".to_string());
    invalid.aliases = Some("good1, !!, good2".to_string());
    let identity = resolve(&inputs(None, Some("bad name!:main"), vec![invalid]));
    let (names, _) = names_of(&identity);
    assert_eq!(names, &["good1", "good2"][..]);
}

/// Row 6 and 7: no matched row -- the tmux session when it is a valid name, else the host.
#[test]
fn rows6_and_7_fall_back_to_tmux_then_host() {
    let identity = resolve(&inputs(None, Some("cortred:main"), Vec::new()));
    let (names, basis) = names_of(&identity);
    assert_eq!(names, &["cortred".to_string()]);
    assert_eq!(basis, BASIS_TMUX);
    // An invalid tmux session name is not a name; the host answers.
    let identity = resolve(&inputs(None, Some("bad name!:main"), Vec::new()));
    let (names, basis) = names_of(&identity);
    assert_eq!(names, &["host9".to_string()]);
    assert_eq!(basis, BASIS_HOST);
    // No tmux target at all: the host.
    let identity = resolve(&inputs(None, None, Vec::new()));
    let (names, basis) = names_of(&identity);
    assert_eq!(names, &["host9".to_string()]);
    assert_eq!(basis, BASIS_HOST);
}

/// A matched row whose dir does not resolve to any project is not evidence of this
/// project: it counts as unregistered (row 6 or 4), never as a conflict.
#[test]
fn an_unresolving_matched_row_reads_as_unregistered() {
    let unresolving = row("cortred", Some("main"), None, None);
    // No AIB_NAME: row 6.
    let identity = resolve(&inputs(
        None,
        Some("cortred:main"),
        vec![unresolving.clone()],
    ));
    let (names, basis) = names_of(&identity);
    assert_eq!((names[0].as_str(), basis), ("cortred", BASIS_TMUX));
    // AIB_NAME set: row 4, and no conflict with the unresolving row.
    let identity = resolve(&inputs(
        Some("other"),
        Some("cortred:main"),
        vec![unresolving],
    ));
    let (names, basis) = names_of(&identity);
    assert_eq!((names[0].as_str(), basis), ("other", BASIS_AIB_NAME));
}

/// #30's row matching under the identity: a named window is never a wildcard, and the
/// same-session no-window rows match only when they name exactly one project.
#[test]
fn row_matching_follows_30s_rules() {
    let other_window = row("cortred", Some("other"), Some("project-a"), Some("/repo/a"));
    // A row for another window of the same session is not a match.
    let identity = resolve(&inputs(
        None,
        Some("cortred:main"),
        vec![other_window.clone()],
    ));
    let (names, basis) = names_of(&identity);
    assert_eq!((names[0].as_str(), basis), ("cortred", BASIS_TMUX));

    // Same-session no-window rows of one project match.
    let none_a = row("cortred", None, Some("project-a"), Some("/repo/a"));
    let identity = resolve(&inputs(None, Some("cortred:main"), vec![none_a.clone()]));
    let (names, basis) = names_of(&identity);
    assert_eq!((names[0].as_str(), basis), ("cortred", BASIS_CLAUDECAT));
}

/// Same-session rows without a window that resolve to different projects disagree: a
/// conflict listing them all (#32 review item 5), not a fall-through to the tmux name --
/// with or without this run's own project known. #30's unique-project rule in
/// `project_candidates` is unchanged.
#[test]
fn same_session_rows_of_different_projects_conflict() {
    let none_a = row("cortred", None, Some("project-a"), Some("/repo/a"));
    let none_b = row("cortred", None, Some("project-b"), Some("/repo/b"));
    for project in [Some("project-a"), None] {
        let mut resolve_inputs = inputs(
            None,
            Some("cortred:main"),
            vec![none_a.clone(), none_b.clone()],
        );
        resolve_inputs.project_id = project.map(str::to_string);
        let identity = resolve(&resolve_inputs);
        let Identity::Conflict(candidates) = identity else {
            panic!("expected a conflict, got {identity:?}")
        };
        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert_eq!(candidates[0].dir, "/repo/a");
        assert_eq!(candidates[1].dir, "/repo/b");
    }
}

/// The project conflict is checked before a row is dropped for having no usable names
/// (#32 review item 1): a foreign, nameless row still conflicts. The row matches the tmux
/// session (so its session cell is valid) but its exported `AIB_NAME` is garbage, which is
/// the one way a matched row can carry no usable name.
#[test]
fn a_foreign_nameless_row_still_conflicts() {
    let nameless_foreign = CacheRow {
        session: Some("cortred".to_string()),
        window: Some("main".to_string()),
        project_id: Some("project-b".to_string()),
        dir: Some("/repo/b".to_string()),
        env: Some("bad name!".to_string()),
        group: Some("also bad".to_string()),
        aliases: Some("!!".to_string()),
    };
    let identity = resolve(&inputs(None, Some("cortred:main"), vec![nameless_foreign]));
    let Identity::Conflict(candidates) = identity else {
        panic!("expected a conflict, got {identity:?}")
    };
    // The nameless row is listed with an empty name; the conflict stands.
    assert_eq!(candidates[0].source, BASIS_CLAUDECAT);
    assert!(candidates[0].name.is_empty(), "{candidates:?}");
}

/// An invalid host fallback makes no call (#32 review item 13): the outcome word
/// `no_name` and its one-line fix.
#[test]
fn an_invalid_host_makes_no_call() {
    let mut resolve_inputs = inputs(None, None, Vec::new());
    resolve_inputs.host = "bad host!".to_string();
    resolve_inputs.project_id = None;
    assert_eq!(resolve(&resolve_inputs), Identity::NoName);
    let view = cort::zonein::BoardView {
        outcome: "no_name",
        ..cort::zonein::BoardView::skipped()
    };
    assert_eq!(
        board_lines(&view, false),
        vec!["board: not read, no usable board name; set AIB_NAME".to_string()]
    );
    assert_eq!(
        board_segment(&view, false),
        "board not read, no usable board name; set AIB_NAME"
    );
}

/// A missing, stale or undecodable cache is no rows: the resolver cannot see it. The
/// freshness reading is the live reader's; here it is the empty-rows table row above.
#[test]
fn valid_name_bounds() {
    for good in ["a", "cortred", "A-b_.09@", &"x".repeat(64)] {
        assert!(valid_name(good), "{good}");
    }
    for bad in [
        "",
        " ",
        "bad name!",
        "a b",
        "a,b",
        "中",
        &"x".repeat(65),
        "a\tb",
    ] {
        assert!(!valid_name(bad), "{bad:?}");
    }
}

// ---------------------------------------------------------------------------
// §4: the reading (pure).
// ---------------------------------------------------------------------------

fn run_exit0(json_text: &str) -> cort::zonein::BoardRun {
    cort::zonein::BoardRun {
        end: cort::zonein::BoardEnd::Exited(0),
        stdout: json_text.as_bytes().to_vec(),
        overflowed: false,
    }
}

fn wire(id: i64, body: &str, created_at: i64) -> Value {
    json!({"id": id, "author": "alice", "body": body, "created_at": created_at})
}

fn pending(boards: Value) -> String {
    json!({"boards": boards}).to_string()
}

/// `To:` parsing: multi-name, case, BOM and stacked headers all count; the groups order
/// to-you mail first, then broadcasts, newest first in each.
#[test]
fn to_headers_parse_and_order_the_groups() {
    let run = run_exit0(&pending(json!([
        {"board": "ops", "receipt": 1, "pending": [
            wire(1, "plain body", 4_000),
            wire(2, "To: CORTRED\nshouted", 3_000),
            wire(3, "\u{feff}To: someone, cortred\nbom", 2_000),
            wire(4, "TO: cortred\nTo: other\nstacked", 1_000),
            wire(5, "To: all\nbroadcast", 5_000),
            wire(6, "To: *\nstar broadcast", 6_000),
            wire(7, "To: other\nsomeone else", 7_000),
        ]}
    ])));
    let view = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    assert_eq!(view.pending, 7);
    assert_eq!(view.to_you, 3);
    let ids: Vec<&str> = view.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        &["2", "3", "4", "6", "5", "7", "1"][..],
        "{:?}",
        view.messages
    );
    assert!(view.messages[0].to_you && !view.messages[0].broadcast);
    assert!(!view.messages[3].to_you && view.messages[3].broadcast);
    assert!(!view.messages[5].to_you && !view.messages[5].broadcast);
    // The listed lines mark the to-you group; the total counts it. No third line: a
    // skipped dispatch call prints nothing (#32 part 2 replaced the fixed
    // `accepted or unfinished dispatches` line).
    let lines = board_lines(&view, false);
    assert_eq!(lines.len(), 6, "{lines:?}");
    for (line, to_you) in lines[..5].iter().zip([true, true, true, false, false]) {
        assert_eq!(line.contains("[to you]"), to_you, "{line}");
    }
    assert!(!lines[5].contains("[to you]"), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l == "board: 7 pending for cortred (3 to you; AIB_NAME)"),
        "{lines:?}"
    );
}

/// A leading bare `Re #N` line sits before the `To:` headers (#32 review item 11): the
/// reply still counts as to-you mail against five newer broadcasts, and `board_title`
/// keeps a sensible title for that form.
#[test]
fn a_leading_re_line_precedes_the_to_headers() {
    let mut broadcasts = Vec::new();
    for id in 2..=6 {
        broadcasts.push(wire(id, "To: all\nbroadcast", 10_000 + id));
    }
    let mut messages = vec![
        wire(1, "Re #1\nTo: cortred\nthe answer", 1_000),
        // Only one reply line may open a body: this `To:` is text, not a header.
        wire(9, "Re #1\nRe #2\nTo: cortred\nquoted", 900),
    ];
    messages.extend(broadcasts);
    let run = run_exit0(&pending(
        json!([{"board": "ops", "receipt": 1, "pending": messages}]),
    ));
    let view = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    assert_eq!(view.to_you, 1);
    // The older to-you reply lists first, ahead of every newer broadcast.
    assert_eq!(view.messages[0].id, "1");
    assert!(view.messages[0].to_you);
    assert!(view.messages[1].broadcast);
    // The title keeps `aib read --titles`' shape for the reply form.
    assert_eq!(view.messages[0].title, "Re #1 the answer");
}

/// Dedup by `(board, id)`, and the total over all messages (§12.8 unchanged).
#[test]
fn dedup_and_totals_stay_over_every_message() {
    let run = run_exit0(&pending(json!([
        {"board": "a", "receipt": 1, "pending": [
            wire(3, "dup", 9_000),
            wire(3, "dup", 9_000),
            wire(1, "one", 1_000),
        ]},
        {"board": "b", "receipt": 1, "pending": [wire(3, "other board", 5_000)]},
    ])));
    let view = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    assert_eq!(view.pending, 3);
    let ids: Vec<&str> = view.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, &["3", "3", "1"][..]);
    assert_eq!(
        board_segment(&view, false),
        "board 3 pending for cortred (0 to you; AIB_NAME)"
    );
}

/// Zero, with and without an incomplete read (#32 §4): a complete read of nothing is a
/// zero total; an incomplete one never says `0 pending`.
#[test]
fn zero_with_and_without_an_incomplete_read() {
    let complete = run_exit0(&pending(json!([])));
    let view = board_view(&complete, None, &["cortred".to_string()], BASIS_TMUX);
    assert_eq!(
        board_lines(&view, false)[0],
        "board: 0 pending for cortred (0 to you; tmux session, not registered in claudecat)"
    );
    // A null receipt and `truncated: true` are both incomplete.
    for body in [
        pending(json!([{"board": "b", "receipt": null, "pending": []}])),
        json!({"truncated": true, "boards": []}).to_string(),
    ] {
        let run = run_exit0(&body);
        let view = board_view(&run, None, &["cortred".to_string()], BASIS_TMUX);
        assert!(view.plus, "{body}");
        assert_eq!(
            board_lines(&view, false)[0],
            "board: none found for cortred, older messages not checked"
        );
        assert_eq!(
            board_segment(&view, false),
            "board none found for cortred, older messages not checked"
        );
    }
}

/// The live client's shape (read 2026-12-17) marks an incomplete read several ways
/// (#32 review item 2): one complete board plus one incomplete one, `no_receipt`,
/// a board's own `truncated`, a root `truncated`, and a non-empty `failed`.
#[test]
fn the_live_shape_marks_incomplete_reads() {
    let live = |boards: Value, extra: Value| -> String {
        let mut root =
            json!({"name": "t", "reader": "cortred", "to": ["cortred"], "boards": boards});
        if let (Some(object), Some(extras)) = (root.as_object_mut(), extra.as_object()) {
            for (key, value) in extras {
                object.insert(key.clone(), value.clone());
            }
        }
        root.to_string()
    };
    let message = wire(1, "To: cortred\nhi", 1_000);
    // One complete board plus one incomplete (null receipt): incomplete, and the kept
    // message still reads to-you.
    let body = live(
        json!([
            {"board": "a", "receipt": 8908, "no_receipt": false, "truncated": false,
             "pending": [message.clone()]},
            {"board": "b", "receipt": null, "no_receipt": false, "truncated": false,
             "pending": []},
        ]),
        json!({}),
    );
    let view = board_view(
        &run_exit0(&body),
        None,
        &["cortred".to_string()],
        BASIS_AIB_NAME,
    );
    assert_eq!((view.outcome, view.pending, view.to_you), ("ok", 1, 1));
    assert!(view.plus, "a null receipt marks the read incomplete");

    // All-complete boards alone read complete.
    let body = live(
        json!([{"board": "a", "receipt": 8908, "no_receipt": false, "truncated": false,
                "pending": [message]}]),
        json!({}),
    );
    let view = board_view(
        &run_exit0(&body),
        None,
        &["cortred".to_string()],
        BASIS_AIB_NAME,
    );
    assert_eq!(view.pending, 1);
    assert!(!view.plus, "every board answered");

    // Each remaining cause on its own.
    for (board_extra, root_extra) in [
        (json!({"no_receipt": true}), json!({})),
        (json!({"truncated": true}), json!({})),
        (json!({}), json!({"truncated": true})),
        (
            json!({}),
            json!({"failed": [{"board": "x", "error": "unreachable"}]}),
        ),
    ] {
        let mut board = json!({"board": "a", "receipt": 8908, "pending": []});
        if let (Some(object), Some(extras)) = (board.as_object_mut(), board_extra.as_object()) {
            for (key, value) in extras {
                object.insert(key.clone(), value.clone());
            }
        }
        let body = live(json!([board]), root_extra);
        let view = board_view(
            &run_exit0(&body),
            None,
            &["cortred".to_string()],
            BASIS_AIB_NAME,
        );
        assert!(view.plus, "{body}");
    }
}

/// Every failure adds the manual command with validated names (#32 §4).
#[test]
fn every_failure_names_the_manual_command() {
    let bodies = [
        (cort::zonein::BoardEnd::NoAib, "no aib"),
        (cort::zonein::BoardEnd::TimedOut, "timeout"),
        (
            cort::zonein::BoardEnd::Exited(2),
            "exit 2: no AIB_NAME, or an aib without pending",
        ),
        (cort::zonein::BoardEnd::Exited(7), "exit 7"),
    ];
    for (end, reason) in bodies {
        let run = cort::zonein::BoardRun {
            end,
            stdout: Vec::new(),
            overflowed: false,
        };
        let view = board_view(
            &run,
            None,
            &["cortred".to_string(), "teamx".to_string()],
            BASIS_AIB_NAME,
        );
        let tail =
            "pending unknown, check: aib pending --all-boards --to cortred,teamx --reader cortred";
        assert_eq!(
            board_lines(&view, false),
            vec![format!("board: unavailable ({reason}); {tail}")],
            "{end:?}"
        );
        assert_eq!(
            board_segment(&view, false),
            format!("board unavailable ({reason}); {tail}"),
            "{end:?}"
        );
    }
    // An invalid name never reaches a command.
    let run = cort::zonein::BoardRun {
        end: cort::zonein::BoardEnd::TimedOut,
        stdout: Vec::new(),
        overflowed: false,
    };
    let view = board_view(&run, None, &["bad name!".to_string()], BASIS_HOST);
    assert_eq!(
        board_lines(&view, false),
        vec!["board: unavailable (timeout)".to_string()]
    );
}

/// The conflict line (#32 §2): each candidate (name, source, project dir) and the fix.
#[test]
fn the_conflict_line_names_every_candidate_and_the_fix() {
    let identity = resolve(&inputs(
        Some("alice"),
        Some("cortred:main"),
        vec![row(
            "cortred",
            Some("main"),
            Some("project-b"),
            Some("/repo/b"),
        )],
    ));
    let Identity::Conflict(candidates) = identity else {
        panic!("expected a conflict")
    };
    let view = cort::zonein::BoardView {
        outcome: "conflict",
        conflict: candidates,
        ..cort::zonein::BoardView::skipped()
    };
    assert_eq!(
        board_lines(&view, false),
        vec![
            "board: not read, identity conflict: cortred (claudecat registration, /repo/b), \
             alice (AIB_NAME, project-a); start from the matching project, or correct \
             AIB_NAME or the claudecat registration"
                .to_string()
        ]
    );
    assert_eq!(
        board_segment(&view, false),
        "board not read, identity conflict: cortred (claudecat registration, /repo/b), \
         alice (AIB_NAME, project-a); start from the matching project, or correct \
             AIB_NAME or the claudecat registration"
    );
}

/// A message already named in the brief's items is not listed again; the total adds
/// `, N already in the items above`. The id match ends at a non-digit and a bare `#id`
/// never matches.
#[test]
fn already_named_messages_are_not_listed_again() {
    let run = run_exit0(&pending(json!([
        {"board": "ops", "receipt": 1, "pending": [
            wire(12, "To: cortred\nfirst", 2_000),
            wire(123, "To: cortred\nsecond", 3_000),
            wire(7, "To: cortred\nkept", 1_000),
        ]}
    ])));
    let mut view = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    let texts = vec![
        "dispatch ops #12 done".to_string(), // exact board #id: suppressed
        "see ops#123 for the rest".to_string(), // no space: suppressed
        "ops #1234 is another one".to_string(), // id 123 runs into a digit: not a match
        "issue #7 stays".to_string(),        // bare #id: never a match
    ];
    mark_already_listed(&mut view, &texts);
    assert_eq!(view.already, 2, "{view:?}");
    let lines = board_lines(&view, false);
    // Five listed lines max, then the total; no fixed dispatch-state line any more
    // (#32 part 2 replaced it with the dispatch part, and this view made no call).
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines
            .iter()
            .all(|l| !l.contains("first") && !l.contains("second")),
        "{lines:?}"
    );
    assert!(lines[0].contains("kept"), "{lines:?}");
    assert_eq!(
        lines[1],
        "board: 3 pending for cortred (3 to you; AIB_NAME), 2 already in the items above"
    );
    // Totals still count every message.
    assert_eq!(view.pending, 3);
    assert_eq!(view.to_you, 3);

    // The board name must start at a token boundary, and no slice may land inside a
    // multibyte character (#32 review item 7): `devops #42` does not name `ops`, and a
    // `測試 #420` does not name `測試` id 42.
    let one_message = |board: &str, id: &str| cort::zonein::BoardView {
        outcome: "ok",
        messages: vec![BoardMessage {
            board: board.to_string(),
            id: id.to_string(),
            ..BoardMessage::default()
        }],
        ..cort::zonein::BoardView::skipped()
    };
    let mut view = one_message("ops", "42");
    mark_already_listed(&mut view, &["devops #42 is another one".to_string()]);
    assert_eq!(view.already, 0, "devops is not ops");
    let mut view = one_message("測試", "42");
    mark_already_listed(&mut view, &["看板上 測試 #420 號".to_string()]);
    assert_eq!(view.already, 0, "the id runs into a digit");
    mark_already_listed(&mut view, &["看板上 測試 #42 號".to_string()]);
    assert_eq!(view.already, 1, "a delimited multibyte board name matches");
}

/// The message line shape (#32 §4): board, id, local MM-DD HH:MM, author, marks, title.
#[test]
fn message_lines_carry_the_local_date_and_marks() {
    let run = run_exit0(&pending(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(9, "To: cortred\nthe title", 1_700_000_000_000),
    ]}])));
    let view = board_view(
        &run,
        Some(2_000_000_000_000),
        &["cortred".to_string()],
        BASIS_AIB_NAME,
    );
    let lines = board_lines(&view, true);
    let line = &lines[0];
    // `ops #9 ` then five `MM-DD` chars, a space, `HH:MM`, then the author and marks.
    let rest = line.strip_prefix("ops #9 ").expect("head");
    let mut parts = rest.splitn(3, ' ');
    let date = parts.next().expect("date");
    let time = parts.next().expect("time");
    let tail = parts.next().expect("author onward");
    assert_eq!(date.len(), 5, "{line}");
    assert_eq!(time.len(), 5, "{line}");
    assert!(date.ends_with(|c: char| c.is_ascii_digit()), "{line}");
    assert_eq!(tail, "alice [to you] [new] the title", "{line}");
    assert_eq!(
        lines[1],
        "board: 1 pending for cortred (1 to you, 1 new; AIB_NAME)"
    );
    // No third line: the dispatch part replaced the fixed accept-state line, and this
    // view made no call (#32 part 2 §3).
    assert_eq!(lines.len(), 2, "{lines:?}");
}

/// BoardMessage defaults keep the pure seam constructible.
#[test]
fn board_message_defaults_are_zerod() {
    assert_eq!(
        BoardMessage::default(),
        BoardMessage {
            board: String::new(),
            id: String::new(),
            author: String::new(),
            title: String::new(),
            is_new: false,
            created_ms: 0,
            to_you: false,
            broadcast: false,
        }
    );
}

/// The brief's JSON gains an additive `board` object (#32 §4), and the usage row carries
/// the board fields only for a run that made a call -- a `Provided` seam made none.
#[test]
fn the_wake_json_gains_an_additive_board_object() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&root).unwrap();
    git_origin(&root, "board-json");
    let ledger = cort::memory_store::Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(cort::remote::SqliteTransport::new().unwrap()),
    )
    .unwrap();
    cort::handoff_store::list_with(&root, None, true, &ledger).unwrap();
    let seed_base = temp.path().join("seedbase");
    let run = run_exit0(&pending(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(5, "To: cortred\nhello", 1),
    ]}])));
    let board = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(5),
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), board),
    )
    .unwrap();
    let board_json = &cli.json["board"];
    assert_eq!(board_json["names"], json!(["cortred"]), "{}", cli.json);
    assert_eq!(board_json["basis"], json!("AIB_NAME"));
    assert_eq!(board_json["outcome"], json!("ok"));
    assert_eq!(board_json["pending"], json!(1));
    assert_eq!(board_json["to_you"], json!(1));
    assert_eq!(board_json["incomplete"], json!(false));
    assert_eq!(board_json["conflict"], json!([]));
    let row = cort::wake::row_fields(&cli.result);
    assert!(
        row.get("board_outcome").is_none(),
        "a seam made no call: {row}"
    );

    // A conflict's candidates ride the same object.
    let conflict = cort::zonein::BoardView {
        outcome: "conflict",
        conflict: vec![BoardConflict {
            name: "cortred".to_string(),
            source: BASIS_CLAUDECAT.to_string(),
            dir: "/repo/b".to_string(),
        }],
        ..cort::zonein::BoardView::skipped()
    };
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(5),
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), conflict),
    )
    .unwrap();
    assert_eq!(
        cli.json["board"]["conflict"],
        json!([{"name": "cortred", "source": "claudecat registration", "dir": "/repo/b"}]),
        "{}",
        cli.json
    );
    assert_eq!(cli.json["board"]["outcome"], json!("conflict"));
    let row = cort::wake::row_fields(&cli.result);
    assert!(
        row.get("board_outcome").is_none(),
        "a conflict made no call: {row}"
    );

    // Every exit 3 is incomplete, and with no valid response the counts in the JSON
    // `board` object are null (#32 review item 10).
    let partial = cort::zonein::BoardRun {
        end: cort::zonein::BoardEnd::Exited(3),
        stdout: pending(json!([{"board": "ops", "receipt": 1, "pending": [
            wire(5, "To: cortred\npartial", 1),
        ]}]))
        .as_bytes()
        .to_vec(),
        overflowed: false,
    };
    let view = board_view(&partial, None, &["cortred".to_string()], BASIS_AIB_NAME);
    assert_eq!(view.outcome, "exit_3");
    assert!(view.plus, "an exit 3 read is incomplete");
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(5),
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), view),
    )
    .unwrap();
    assert_eq!(cli.json["board"]["outcome"], json!("exit_3"));
    assert_eq!(cli.json["board"]["pending"], Value::Null, "{}", cli.json);
    assert_eq!(cli.json["board"]["to_you"], Value::Null, "{}", cli.json);
    assert_eq!(cli.json["board"]["incomplete"], json!(true));
}

/// The `aib dispatch list --json` answer shape (#32 part 2 §1), with the given rows.
fn dispatch_answer(dispatches: Value) -> String {
    json!({"to": ["cortred"], "reader": "cortred", "truncated": false, "dispatches": dispatches})
        .to_string()
}

/// One dispatch row as the live answer gives it (#32 part 2 §1): `at` sets both
/// `accepted_at` and `marked_at` -- each line reads the one its state sorts by.
fn dispatch_row(board: &str, id: i64, state: &str, assignee: Option<&str>, at: i64) -> Value {
    json!({
        "board": board, "id": id, "for": null, "mode": "one", "to": ["tools"],
        "state": state, "author": "ainews@nuc11i5", "title": format!("title {id}"),
        "created_at": 0, "read": true, "no_receipt": false, "marked_by": "ainews",
        "marked_at": at, "assignee": assignee, "verified": false, "accepted_at": at,
        "done_at": null, "evidence": null, "cancelled_by": null, "cancelled_at": null,
        "updated_at": 0,
    })
}

/// The brief's JSON gains an additive `dispatches` object (#32 part 2 §4): the second
/// call's answer with its own outcome, counts null when the call did not answer,
/// `incomplete` saying whether they are a lower bound, and the listed rows as `items`
/// (board, id, state, assignee, at, title). The usage row's dispatch fields follow the
/// board's gate: this `Provided` seam made no call, so it carries none.
#[test]
fn the_wake_json_gains_an_additive_dispatches_object() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&root).unwrap();
    git_origin(&root, "dispatch-json");
    let ledger = cort::memory_store::Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(cort::remote::SqliteTransport::new().unwrap()),
    )
    .unwrap();
    cort::handoff_store::list_with(&root, None, true, &ledger).unwrap();
    let seed_base = temp.path().join("seedbase");
    // The mail part answered one message; the dispatch part holds one accepted row of
    // ours, one open one, one taken by another name.
    let mail = run_exit0(&pending(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(5, "To: cortred\nhello", 1),
    ]}])));
    let dispatch = run_exit0(&dispatch_answer(json!([
        dispatch_row("claude-code", 10527, "accepted", Some("cortred"), 100),
        dispatch_row("claude-code", 10530, "open", None, 200),
        dispatch_row("claude-code", 10531, "accepted", Some("ccnuc"), 300),
    ])));
    let mut board = board_view(&mail, None, &["cortred".to_string()], BASIS_AIB_NAME);
    board.dispatch = cort::zonein::dispatch_view(&dispatch, &["cortred".to_string()]);
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(2),
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), board),
    )
    .unwrap();
    let dispatches = &cli.json["dispatches"];
    assert_eq!(dispatches["outcome"], json!("ok"), "{}", cli.json);
    assert_eq!(dispatches["accepted_by_you"], json!(1), "{}", cli.json);
    assert_eq!(dispatches["open"], json!(1), "{}", cli.json);
    assert_eq!(dispatches["by_others"], json!(1), "{}", cli.json);
    assert_eq!(dispatches["incomplete"], json!(false), "{}", cli.json);
    assert_eq!(
        dispatches["items"],
        json!([
            {"board": "claude-code", "id": "10527", "state": "accepted",
             "assignee": "cortred", "at": 100, "title": "title 10527"},
            {"board": "claude-code", "id": "10530", "state": "open",
             "assignee": null, "at": 200, "title": "title 10530"},
        ]),
        "{}",
        cli.json
    );
    // The seam made no call, so the usage row carries no dispatch fields (#32 part 2
    // §4, the board's gate).
    let row = cort::wake::row_fields(&cli.result);
    assert!(row.get("dispatch_outcome").is_none(), "{row}");
    assert!(row.get("dispatch_open").is_none(), "{row}");
    assert!(row.get("dispatch_accepted").is_none(), "{row}");

    // A failed call: the object stays with its own outcome and null counts (#32 part
    // 2 §4), and no items.
    let mut board = board_view(&mail, None, &["cortred".to_string()], BASIS_AIB_NAME);
    board.dispatch = cort::zonein::dispatch_view(
        &cort::zonein::BoardRun {
            end: cort::zonein::BoardEnd::TimedOut,
            stdout: Vec::new(),
            overflowed: false,
        },
        &["cortred".to_string()],
    );
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(2),
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), board),
    )
    .unwrap();
    let dispatches = &cli.json["dispatches"];
    assert_eq!(dispatches["outcome"], json!("timeout"), "{}", cli.json);
    assert_eq!(dispatches["accepted_by_you"], Value::Null, "{}", cli.json);
    assert_eq!(dispatches["open"], Value::Null, "{}", cli.json);
    assert_eq!(dispatches["by_others"], Value::Null, "{}", cli.json);
    assert_eq!(dispatches["incomplete"], json!(true), "{}", cli.json);
    assert_eq!(dispatches["items"], json!([]), "{}", cli.json);

    // No call was made (a skipped dispatch): no object at all.
    let cli = cort::wake::run_cli_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Startup,
        &cort::probe::Trust::empty(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(2),
        &seed_base,
        cort::zonein::SideReads::Provided(
            cort::zonein::ScanInput::default(),
            board_view(&mail, None, &["cortred".to_string()], BASIS_AIB_NAME),
        ),
    )
    .unwrap();
    assert!(
        cli.json.get("dispatches").is_none(),
        "a skipped dispatch prints no object: {}",
        cli.json
    );
}

/// The dedup uses only the items the brief displays (#32 review item 6): a compact
/// brief caps its own seed at `MAX_SEEDED_LINES` (8), so a message named only in a seed
/// item beyond the cap is still listed, while one named inside the cap is not.
#[test]
fn dedup_uses_only_displayed_seed_items() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&root).unwrap();
    git_origin(&root, "board-caps");
    let ledger = cort::memory_store::Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(cort::remote::SqliteTransport::new().unwrap()),
    )
    .unwrap();
    cort::handoff_store::list_with(&root, None, true, &ledger).unwrap();
    let seed_base = temp.path().join("seedbase");
    // Ten items; the brief shows the first eight. Item 1 names one message (suppressed),
    // item 9 names another (beyond the cap: still listed).
    let items: Vec<cort::snap_seed::SeedItem> = (0..10)
        .map(|i| cort::snap_seed::SeedItem {
            kind: cort::snap_seed::ItemKind::Background,
            id: format!("t{i}"),
            text: if i == 1 {
                "ops #1 settled in the items".to_string()
            } else if i == 9 {
                "ops #9 only in the unshown tail".to_string()
            } else {
                format!("background t{i}: work")
            },
            fire_at_ns: None,
            output_path: None,
            zoneout_output_bytes: None,
            zoneout_output_mtime_ns: None,
        })
        .collect();
    cort::seed_store::write_seed(
        &seed_base,
        "s1",
        &mut cort::snap_seed::Seed {
            items,
            ..cort::snap_seed::Seed::default()
        },
    )
    .unwrap();
    let run = run_exit0(&pending(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(1, "To: cortred\nin items", 2_000),
        wire(9, "To: cortred\nin the tail", 1_000),
    ]}])));
    let board = board_view(&run, None, &["cortred".to_string()], BASIS_AIB_NAME);
    let result = cort::wake::run_with_seed(
        &ledger,
        &root,
        "s1",
        cort::wake::Source::Resume,
        &seed_base,
        cort::zonein::SideReads::Provided(cort::zonein::ScanInput::default(), board),
    );
    let t = result.text.as_deref().expect("a brief");
    assert!(!t.contains("in items"), "named inside the cap: {t}");
    assert!(t.contains("in the tail"), "named beyond the cap: {t}");
    assert!(
        t.contains(
            "board: 2 pending for cortred (2 to you; AIB_NAME), 1 already in the items above"
        ),
        "{t}"
    );
}

// ---------------------------------------------------------------------------
// §5: the process tests, with a stub `aib` and a stub `tmux` on PATH.
// ---------------------------------------------------------------------------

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

fn typed(text: &str) -> Value {
    json!({"type": "text", "value": text})
}

fn typed_null() -> Value {
    json!({"type": "null"})
}

/// The fake `aib`'s recorded calls, one record per invocation, each the argv joined by
/// newlines (#32 review item 14).
fn fake_aib_calls(argfile: &Path) -> Vec<String> {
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

/// The fake's recorded child pid: waits for the file to exist with a number in it, so a
/// missing pid file is a failure -- `kill -0 ""` fails, which a poll reading the file
/// as an empty string would treat as the child already being dead.
fn waited_pid(pidfile: &Path) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let pid = fs::read_to_string(pidfile)
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no pid recorded in {pidfile:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One fleet-sessions row in the live cache's shapes (read 2026-12-17): host, session,
/// window, dir, name, start, ..., env (10, a JSON object of strings), group (16, plain
/// text), aliases (17, a JSON array of strings).
fn typed_row(host: &str, session: &str, window: Option<&str>, dir: &Path) -> Vec<Value> {
    typed_row_env(host, session, window, dir, None, None, None)
}

#[allow(clippy::too_many_arguments)]
fn typed_row_env(
    host: &str,
    session: &str,
    window: Option<&str>,
    dir: &Path,
    env: Option<&str>,
    group: Option<&str>,
    aliases: Option<&[&str]>,
) -> Vec<Value> {
    let mut cells: Vec<Value> = (0..18).map(|_| typed_null()).collect();
    cells[0] = typed(host);
    cells[1] = typed(session);
    if let Some(window) = window {
        cells[2] = typed(window);
    }
    cells[3] = typed(&dir.display().to_string());
    // Cell 10: the env as a JSON object of strings (an absent AIB_NAME is `{}`);
    // cell 17: aliases as a JSON array of strings (none is `[]`).
    cells[10] = typed(&json!({"AIB_NAME": env}).to_string());
    if let Some(group) = group {
        cells[16] = typed(group);
    }
    cells[17] = typed(&json!(aliases.unwrap_or(&[])).to_string());
    cells
}

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    claudecat: PathBuf,
    db_path: PathBuf,
    path: std::ffi::OsString,
    envs: Vec<(&'static str, String)>,
    board_json: PathBuf,
    argfile: PathBuf,
    host: String,
}

impl Bin {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("cort-board-id-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        git_origin(&root, "board-id");
        let aib_dir = temp.path().join("aib-bin");
        fs::create_dir(&aib_dir).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_aib"), aib_dir.join("aib")).unwrap();
        // #38: the squad call never reaches the real claudecat either.
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_aib"), aib_dir.join("claudecat"))
            .unwrap();
        let tmux_dir = temp.path().join("tmux-bin");
        fs::create_dir(&tmux_dir).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_tmux"), tmux_dir.join("tmux")).unwrap();
        let host = cort::measure::host_name();
        let board_json = temp.path().join("board.json");
        fs::write(&board_json, r#"{"name":"t","boards":[]}"#).unwrap();
        let board_env = ("FAKE_AIB_JSON", board_json.display().to_string());
        let argfile = temp.path().join("aib-args");
        let host_path: Vec<PathBuf> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        let joined =
            std::env::join_paths([aib_dir, tmux_dir].into_iter().chain(host_path)).unwrap();
        Bin {
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
            claudecat: temp.path().join("claudecat"),
            db_path: temp.path().join("wake.db"),
            board_json,
            argfile: argfile.clone(),
            path: joined,
            envs: vec![
                board_env,
                ("FAKE_AIB_ARGFILE", argfile.display().to_string()),
                ("FAKE_TMUX_TARGET", "cortred:main".to_string()),
                ("TMUX_PANE", "%9".to_string()),
            ],
            host,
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
        let ledger = cort::memory_store::Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(cort::remote::SqliteTransport::open(&self.db_path).unwrap()),
        )
        .unwrap();
        cort::handoff_store::list_with(&self.root, None, true, &ledger).unwrap();
    }

    fn write_cache(&self, rows: Vec<Vec<Value>>) {
        fs::create_dir_all(&self.claudecat).unwrap();
        let now = i64::try_from(now_ns() / 1_000_000_000).unwrap_or(i64::MAX);
        fs::write(
            self.claudecat.join("fleet-sessions.json"),
            json!({"fetched_at": now, "rows": rows}).to_string(),
        )
        .unwrap();
    }

    fn write_board(&self, boards: Value) {
        fs::write(
            &self.board_json,
            json!({"name": "t", "boards": boards}).to_string(),
        )
        .unwrap();
    }

    fn hook(&self, source: &str, session: &str) -> Output {
        let payload = json!({
            "hook_event_name": "SessionStart", "session_id": session, "source": source,
            "model": "glm-5.3", "cwd": self.root,
        })
        .to_string();
        self.run_stdin(
            &["hook-wake", "--harness", "claude-code"],
            &payload,
            self.root.clone(),
        )
    }

    fn run_stdin(&self, args: &[&str], payload: &str, cwd: PathBuf) -> Output {
        self.run_stdin_with(args, &[], payload, cwd)
    }

    /// [`Bin::run_stdin`] with extra environment pairs (a headless switch, say).
    fn run_stdin_with(
        &self,
        args: &[&str],
        extra: &[(&str, &str)],
        payload: &str,
        cwd: PathBuf,
    ) -> Output {
        use std::io::Write;
        let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
        command
            .args(args)
            .env_clear()
            .env("PATH", &self.path)
            .envs(self.envs.iter().map(|(k, v)| (k, v)))
            .envs(extra.iter().copied())
            .env("HOME", self._temp.path())
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "board-id-test")
            .env("CORT_TEST_WAKE_SQLITE_DB", &self.db_path)
            .env("CLAUDECAT_DATA_DIR", &self.claudecat)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// The fake `aib`'s recorded calls, one record per invocation (#32 review item 14):
    /// exactly one entry per call the test caused.
    fn calls(&self) -> Vec<String> {
        fake_aib_calls(&self.argfile)
    }

    /// The last `hook-wake` usage row, parsed.
    fn last_row(&self) -> Value {
        let db = rusqlite::Connection::open(self.cache.join("usage.db")).unwrap();
        let mut stmt = db
            .prepare(
                "SELECT args_summary FROM command_log WHERE command = 'hook-wake' ORDER BY rowid",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
            .last()
            .expect("a hook-wake row")
    }

    fn brief_of(out: &Output) -> String {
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
    }
}

/// Every source calls with the right `--to` and `--reader` under the resolved identity,
/// and no run uses any verb but `pending` (#32 §3, §5). Here `AIB_NAME` names the reader.
#[test]
fn every_source_calls_with_the_resolved_to_and_reader() {
    let bin = Bin::new();
    bin.configure();
    bin.write_board(json!([{"board": "ops", "receipt": 1, "pending": [
        wire(5, "To: cortred\nhello", 1),
    ]}]));
    let mut with_name = Bin {
        envs: bin
            .envs
            .iter()
            .cloned()
            .chain([("AIB_NAME", "cortred".to_string())])
            .collect(),
        ..Bin::new()
    };
    with_name.board_json = bin.board_json.clone();
    with_name.argfile = bin.argfile.clone();
    with_name.configure();
    for source in ["startup", "resume", "clear", "compact"] {
        let _ = fs::remove_file(&with_name.argfile);
        let out = with_name.hook(source, "s1");
        let brief = Bin::brief_of(&out);
        assert!(
            brief.contains("board: 1 pending for cortred (1 to you; AIB_NAME)"),
            "{source}: {brief}"
        );
        assert!(brief.contains("[to you] hello"), "{source}: {brief}");
        // Both verbs are called, with the same names (#32 part 2 §2, §5).
        assert_eq!(
            sorted_calls(&with_name.calls()),
            both_calls("cortred"),
            "{source}"
        );
        // The usage row carries the board fields on every source that made a call
        // (#32 §4), not only a compact -- and the dispatch fields beside them (#32 part
        // 2 §4), with the same gate: the stub answered an empty dispatch list.
        let row = with_name.last_row();
        assert_eq!(row["source"], json!(source), "{row}");
        assert_eq!(row["board_outcome"], json!("ok"), "{source}: {row}");
        assert_eq!(row["board_pending"], json!(1), "{source}: {row}");
        assert_eq!(row["board_new"], json!(0), "{source}: {row}");
        assert_eq!(row["dispatch_outcome"], json!("ok"), "{source}: {row}");
        assert_eq!(row["dispatch_open"], json!(0), "{source}: {row}");
        assert_eq!(row["dispatch_accepted"], json!(0), "{source}: {row}");
        assert!(
            brief.contains(
                "dispatches: none open or accepted for cortred (only marked messages count)"
            ),
            "{source}: {brief}"
        );
    }
}

/// A conflict spawns no `aib` at all (#32 §2, §5).
#[test]
fn a_conflict_spawns_no_aib() {
    let bin = Bin::new();
    bin.configure();
    let other_root = bin._temp.path().join("repo-b");
    fs::create_dir(&other_root).unwrap();
    git_origin(&other_root, "board-id-b");
    bin.write_cache(vec![typed_row(
        &bin.host,
        "cortred",
        Some("main"),
        &other_root,
    )]);
    let out = bin.hook("startup", "s1");
    let brief = Bin::brief_of(&out);
    assert!(
        brief.contains(&format!(
            "board: not read, identity conflict: cortred (claudecat registration, {})",
            other_root.display()
        )),
        "{brief}"
    );
    assert!(
        brief.contains(
            "start from the matching project, or correct AIB_NAME or the claudecat registration"
        ),
        "{brief}"
    );
    assert!(bin.calls().is_empty(), "a conflict must not spawn aib");
}

/// The degraded `cort zonein` path resolves the project id locally from the root
/// (`session_project_ids`) whenever that works, so the foreign-project conflict still
/// applies when only the database is missing; when the project truly is unknown a
/// matched row is still used, with the project-not-checked basis (#32 review item 3).
#[test]
fn degraded_zonein_resolves_the_project_locally() {
    // Only the database is missing: the root's origin names this project, and the
    // registration points at another one -- the conflict stands.
    let bin = Bin::new();
    let other_root = bin._temp.path().join("repo-b");
    fs::create_dir(&other_root).unwrap();
    git_origin(&other_root, "board-id-b");
    bin.write_cache(vec![typed_row(
        &bin.host,
        "cortred",
        Some("main"),
        &other_root,
    )]);
    let out = bin.run_stdin(
        &["zonein", "--session", "s1", "-f", "json"],
        "{}",
        bin.root.clone(),
    );
    assert_eq!(out.status.code(), Some(0));
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let joined = payload["lines"].to_string();
    assert!(
        joined.contains(&format!(
            "board: not read, identity conflict: cortred (claudecat registration, {})",
            other_root.display()
        )),
        "{payload}"
    );
    assert!(
        bin.calls().is_empty(),
        "no database, no call for a conflict"
    );

    // The project truly is unknown (a bare directory): the row still names the reader,
    // with the basis that says the project was not checked.
    let bare = bin._temp.path().join("bare");
    fs::create_dir(&bare).unwrap();
    let out = bin.run_stdin(
        &["zonein", "--session", "s1", "-f", "json"],
        "{}",
        bare.clone(),
    );
    assert_eq!(out.status.code(), Some(0));
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    let joined = payload["lines"].to_string();
    assert!(
        joined.contains(
            "board: 0 pending for cortred (0 to you; claudecat registration, project not checked)"
        ),
        "{payload}"
    );
    // Both verbs, exactly once each, with the same names (#32 part 2 §5).
    assert_eq!(sorted_calls(&bin.calls()), both_calls("cortred"));
}

/// `cort zonein` honours headless (`CORT_WAKE_CLAIM=0` or an `sdk-*` entrypoint) on both
/// the normal and the degraded path: no `aib`, `board: skipped` (#32 review item 4).
#[test]
fn headless_zonein_reads_no_board_on_either_path() {
    for switch in ["CLAUDE_CODE_ENTRYPOINT", "CORT_WAKE_CLAIM"] {
        let value = match switch {
            "CLAUDE_CODE_ENTRYPOINT" => "sdk-test",
            _ => "0",
        };
        // Degraded path: no database configured.
        let bin = Bin::new();
        let out = bin.run_stdin_with(
            &["zonein", "--session", "s1", "-f", "json"],
            &[(switch, value)],
            "{}",
            bin.root.clone(),
        );
        assert_eq!(out.status.code(), Some(0), "{switch}");
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            payload["lines"].to_string().contains("board: skipped"),
            "{switch}: {payload}"
        );
        assert!(bin.calls().is_empty(), "{switch} called aib headlessly");

        // Normal path: configured, the sqlite seam behind the ledger (`configure`
        // provisions it).
        let bin = Bin::new();
        bin.configure();
        let out = bin.run_stdin_with(
            &["zonein", "--session", "s1", "-f", "json"],
            &[(switch, value)],
            "{}",
            bin.root.clone(),
        );
        assert_eq!(out.status.code(), Some(0), "{switch}");
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            payload["lines"].to_string().contains("board: skipped"),
            "{switch}: {payload}"
        );
        assert!(
            !payload["lines"].to_string().contains("roles: unavailable"),
            "{switch}: the normal path reads the database: {payload}"
        );
        assert!(bin.calls().is_empty(), "{switch} called aib headlessly");
    }
    // The control: the same configured run without a headless switch makes exactly one
    // call and reads the board.
    let bin = Bin::new();
    bin.configure();
    let out = bin.run_stdin(
        &["zonein", "--session", "s1", "-f", "json"],
        "{}",
        bin.root.clone(),
    );
    assert_eq!(out.status.code(), Some(0));
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        payload["lines"]
            .to_string()
            .contains("board: 0 pending for cortred"),
        "{payload}"
    );
    assert_eq!(
        bin.calls().len(),
        2,
        "exactly two calls: pending and dispatch list"
    );
}

/// A claudecat registration of this project names the reader, tmux session unregistered
/// falls to the session name, and no registration falls to the host (#32 §2 rows 5-7).
#[test]
fn the_live_identity_follows_the_table() {
    // Row 5: a typed-cell registration of this project, with the live cell shapes --
    // env `{}`, group text, aliases as a JSON array (#32 review item 1).
    let bin = Bin::new();
    bin.configure();
    bin.write_cache(vec![typed_row_env(
        &bin.host,
        "cortred",
        Some("main"),
        &bin.root,
        None,
        Some("teamx"),
        Some(&["al1", "al2"]),
    )]);
    let out = bin.hook("startup", "s1");
    let brief = Bin::brief_of(&out);
    assert!(
        brief.contains("board: 0 pending for cortred (0 to you; claudecat registration)"),
        "{brief}"
    );
    assert_eq!(
        sorted_calls(&bin.calls()),
        both_calls("cortred,teamx,al1,al2")
    );

    // The row's exported AIB_NAME (an env object with the key) replaces the session
    // name; an undecodable cell is absent, so the session name answers.
    let bin = Bin::new();
    bin.configure();
    let mut cells = typed_row_env(
        &bin.host,
        "cortred",
        Some("main"),
        &bin.root,
        Some("nuc"),
        None,
        None,
    );
    bin.write_cache(vec![cells.clone()]);
    let brief = Bin::brief_of(&bin.hook("startup", "s1"));
    assert!(
        brief.contains("board: 0 pending for nuc (0 to you; claudecat registration)"),
        "{brief}"
    );
    assert_eq!(sorted_calls(&bin.calls()), both_calls("nuc"));
    cells[10] = typed("not json");
    bin.write_cache(vec![cells]);
    let brief = Bin::brief_of(&bin.hook("startup", "s1"));
    assert!(
        brief.contains("board: 0 pending for cortred (0 to you; claudecat registration)"),
        "{brief}"
    );

    // Row 6: no registration for the tmux session.
    let bin = Bin::new();
    bin.configure();
    bin.write_cache(vec![typed_row(&bin.host, "other", None, &bin.root)]);
    let out = bin.hook("startup", "s1");
    let brief = Bin::brief_of(&out);
    assert!(
        brief.contains(
            "board: 0 pending for cortred (0 to you; tmux session, not registered in claudecat)"
        ),
        "{brief}"
    );
    assert_eq!(
        sorted_calls(&bin.calls()),
        both_calls("cortred"),
        "both verbs under the tmux name"
    );

    // Row 7: no cache and no tmux pane at all -- the host name (through
    // `measure::host_name`, so this runs on macOS too). With a tmux session row 6
    // always answers first, so this run has no TMUX_PANE.
    let mut bin = Bin::new();
    bin.envs.retain(|(key, _)| *key != "TMUX_PANE");
    bin.configure();
    let out = bin.hook("startup", "s1");
    let brief = Bin::brief_of(&out);
    let host = &bin.host;
    // A CI runner's host name can be over the 64 characters a board name may have.
    if !cort::board_identity::valid_name(host) {
        assert!(
            brief.contains("board: not read, no usable board name; set AIB_NAME"),
            "{brief}"
        );
        assert!(bin.calls().is_empty());
        return;
    }
    assert!(
        brief.contains(&format!(
            "board: 0 pending for {host} (0 to you; host name only; mail to a session name is not seen)"
        )),
        "{brief}"
    );
    assert_eq!(sorted_calls(&bin.calls()), both_calls(host));
}

/// A stalled `aib` still ends inside the hook's limit with the unknown line (#32 §5; the
/// evidence paragraph: IPv6 makes 15-25 s calls against a 4 s bound, and a timeout is a
/// normal outcome that must read as unknown). Both calls stall (#32 part 2 §2): each
/// keeps its own outcome, and both groups are dead by the end of the run.
#[test]
fn a_stalled_aib_ends_inside_the_hook_limit_with_the_unknown_line() {
    let mut bin = Bin::new();
    bin.configure();
    bin.envs.push(("FAKE_AIB_HANG", "1".into()));
    let board_pidfile = bin._temp.path().join("board.pid");
    let dispatch_pidfile = bin._temp.path().join("dispatch.pid");
    bin.envs.push((
        "FAKE_AIB_PENDING_PIDFILE",
        board_pidfile.display().to_string(),
    ));
    bin.envs.push((
        "FAKE_AIB_DISPATCH_PIDFILE",
        dispatch_pidfile.display().to_string(),
    ));
    bin.envs
        .push(("CORT_ZONEIN_BOARD_TIMEOUT_MS", "400".into()));
    let started = std::time::Instant::now();
    let out = bin.hook("startup", "s1");
    let brief = Bin::brief_of(&out);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_secs(6),
        "{elapsed:?}"
    );
    assert!(
        brief.contains(
            "board: unavailable (timeout); pending unknown, check: aib pending --all-boards --to cortred --reader cortred"
        ),
        "{brief}"
    );
    // The dispatch part failed on its own, with its own unknown line (#32 part 2 §3).
    assert!(
        brief.contains(
            "dispatches: unknown (timeout), check: aib dispatch list --all-boards --to cortred --reader cortred"
        ),
        "{brief}"
    );
    // Both stalled children are gone. Each pid file is waited for first: a missing file
    // must not read as dead (`kill -0 ""` fails, which the old poll loop treated as the
    // child already being gone).
    for pidfile in [&board_pidfile, &dispatch_pidfile] {
        let pid = waited_pid(pidfile);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Command::new("kill")
            .args(["-0", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "board child outlived the call: {pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A bare-directory auto-read with a typed-cell cache resolves the project (#32 §1, §5):
/// every real row used to be dropped because `cell_text` read plain scalars only.
#[test]
fn a_bare_directory_auto_read_resolves_through_typed_cells() {
    let mut bin = Bin::new();
    // The pane sits in the registered session; a later duplicate env wins in `Command`.
    bin.envs
        .push(("FAKE_TMUX_TARGET", "auto1:main".to_string()));
    bin.configure();
    // A registration whose window cell is typed-null: the same-session wildcard (#30),
    // for this project.
    bin.write_cache(vec![typed_row(&bin.host, "auto1", None, &bin.root)]);
    let bare = bin._temp.path().join("bare");
    fs::create_dir(&bare).unwrap();
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": "s1", "source": "startup",
        "model": "glm-5.3", "cwd": bare,
    })
    .to_string();
    let out = bin.run_stdin(
        &["hook-wake", "--harness", "claude-code"],
        &payload,
        bare.clone(),
    );
    let brief = Bin::brief_of(&out);
    // The typed cells resolved the project (the #30 auto-read) and the board ran under
    // the registered session's identity.
    assert!(
        brief.contains(&format!("project: {} (via", bin.root.display())),
        "{brief}"
    );
    assert!(
        brief.contains("board: 0 pending for auto1 (0 to you; claudecat registration)"),
        "{brief}"
    );
    assert_eq!(
        sorted_calls(&bin.calls()),
        both_calls("auto1"),
        "both verbs under the registered session's identity"
    );
}

/// #38: the brief shows claudecat's answer for this tmux session as one line beside the
/// board, read with the one read-only verb -- and any failure is one line, never a
/// missing brief.
#[test]
fn the_squad_line_shows_claudecats_answer_and_survives_its_failure() {
    let bin = Bin::new();
    bin.configure();
    let answer = bin._temp.path().join("whoami.json");
    fs::write(
        &answer,
        json!({
            "known": true, "squad": "tools", "is_captain": false,
            "captain": {"label": "隊長（監督指定）", "host": "NUC11i5", "session": "persona",
                        "state": null, "basis": null, "quote": null, "by": null},
            "host_coordinator": null, "steward": null,
        })
        .to_string(),
    )
    .unwrap();
    let squad_args = bin._temp.path().join("claudecat-args");
    let squad_cwd = bin._temp.path().join("claudecat-cwd");
    let run = |extra: &[(&str, &str)]| {
        let mut env: Vec<(&str, &str)> = vec![
            ("FAKE_CLAUDECAT_JSON", answer.to_str().unwrap()),
            ("FAKE_CLAUDECAT_ARGFILE", squad_args.to_str().unwrap()),
            ("FAKE_CLAUDECAT_CWDFILE", squad_cwd.to_str().unwrap()),
        ];
        env.extend_from_slice(extra);
        let payload = json!({
            "hook_event_name": "SessionStart", "session_id": "s1", "source": "startup",
            "model": "glm-5.3", "cwd": bin.root,
        })
        .to_string();
        Bin::brief_of(&bin.run_stdin_with(
            &["hook-wake", "--harness", "claude-code"],
            &env,
            &payload,
            bin._temp.path().to_path_buf(),
        ))
    };
    let brief = run(&[]);
    assert!(
        brief.contains("\nsquad: tools · 隊長（監督指定） NUC11i5/persona\n"),
        "{brief}"
    );
    let line = brief
        .lines()
        .position(|l| l.starts_with("squad: "))
        .unwrap();
    let board = brief
        .lines()
        .position(|l| l.starts_with("board: "))
        .unwrap();
    assert!(
        line < board,
        "the squad line leads the board section: {brief}"
    );
    let calls = fs::read_to_string(&squad_args).unwrap();
    assert_eq!(calls, "fleet\nwhoami\n--as\n./cortred\n--json\n\n");
    // claudecat works out the squad from the project directory, wherever the hook ran.
    assert_eq!(
        fs::canonicalize(fs::read_to_string(&squad_cwd).unwrap()).unwrap(),
        fs::canonicalize(&bin.root).unwrap()
    );
    // A failing claudecat (no answer, exit 3) is one line, and the board still reads.
    let broken = bin._temp.path().join("whoami-broken.json");
    fs::write(&broken, "connection failed").unwrap();
    let brief = run(&[
        ("FAKE_CLAUDECAT_JSON", broken.to_str().unwrap()),
        ("FAKE_CLAUDECAT_EXIT", "3"),
    ]);
    assert!(brief.contains("\nsquad: 讀不到 (exit 3)\n"), "{brief}");
    assert!(brief.lines().any(|l| l.starts_with("board: ")), "{brief}");
}
