//! Pure tests for `cort::wake_check`: event model, lenient parse, fold, write bounds.

use cort::wake_check::{self, EventKind, Folded, WakeCheckEvent};

fn event(id: &str, kind: EventKind, check: &str, at: i128) -> WakeCheckEvent {
    WakeCheckEvent {
        id: id.to_string(),
        kind,
        check: Some(check.to_string()),
        probe: None,
        expect: None,
        if_missing: None,
        role: None,
        seat: None,
        recorded_at: at.to_string(),
        recorded_machine: Some("testmachine".to_string()),
        recorded_machine_source: Some("test".to_string()),
        harness: None,
    }
}

fn add(id: &str, check: &str, at: i128, probe: &str) -> WakeCheckEvent {
    let mut e = event(id, EventKind::Add, check, at);
    e.probe = Some(probe.to_string());
    e
}

fn names(folded: &Folded) -> Vec<(String, String)> {
    folded
        .checks
        .iter()
        .map(|c| (c.name.clone(), c.probe.clone()))
        .collect()
}

#[test]
fn fold_keeps_one_check_per_name() {
    let folded = wake_check::fold(vec![
        add("aa", "nuc-online", 1, "ping -c1 nuc"),
        add("bb", "turso-reachable", 2, "cort measure health"),
    ]);
    assert_eq!(
        names(&folded),
        vec![
            ("nuc-online".to_string(), "ping -c1 nuc".to_string()),
            (
                "turso-reachable".to_string(),
                "cort measure health".to_string()
            ),
        ]
    );
    assert!(folded.orphan_events.is_empty());
    // Every field of the winning add is carried.
    let mut full = add("cc", "full", 3, "true");
    full.expect = Some(".*".to_string());
    full.if_missing = Some("start the NUC".to_string());
    full.role = Some("coordinator".to_string());
    let folded = wake_check::fold(vec![full]);
    let c = &folded.checks[0];
    assert_eq!(c.name, "full");
    assert_eq!(c.expect.as_deref(), Some(".*"));
    assert_eq!(c.if_missing.as_deref(), Some("start the NUC"));
    assert_eq!(c.role.as_deref(), Some("coordinator"));
    assert_eq!(c.add.id, "cc");
    assert_eq!(c.last_activity, "3");
}

#[test]
fn fold_latest_add_wins() {
    let folded = wake_check::fold(vec![
        add("aa", "same-name", 1, "first probe"),
        add("bb", "same-name", 2, "second probe"),
    ]);
    assert_eq!(
        names(&folded),
        vec![("same-name".to_string(), "second probe".to_string())]
    );
    // Both events stay in the history; the winner is the later add.
    let events = &folded.checks[0].events;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(folded.checks[0].add.id, "bb");
    assert_eq!(folded.checks[0].last_activity, "2");
}

#[test]
fn fold_orders_by_recorded_at_not_input_order() {
    // The later add is first in the input vector; the fold must order by recorded_at.
    let folded = wake_check::fold(vec![
        add("bb", "same-name", 20, "second probe"),
        add("aa", "same-name", 10, "first probe"),
    ]);
    assert_eq!(
        names(&folded),
        vec![("same-name".to_string(), "second probe".to_string())]
    );
    // Same recorded_at: the id breaks the tie, deterministically.
    let folded = wake_check::fold(vec![
        add("zz", "tie", 5, "z probe"),
        add("aa", "tie", 5, "a probe"),
    ]);
    assert_eq!(
        names(&folded),
        vec![("tie".to_string(), "z probe".to_string())]
    );
}

#[test]
fn fold_checks_listed_in_name_order() {
    // The probes anti-correlate with the names, so a sort by probe (or by insertion)
    // cannot pass off as the name order the runner relies on.
    let folded = wake_check::fold(vec![
        add("aa", "zeta", 1, "c"),
        add("bb", "alpha", 2, "a"),
        add("cc", "mid-check", 3, "m"),
    ]);
    let listed: Vec<&str> = folded.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(listed, ["alpha", "mid-check", "zeta"]);
}

#[test]
fn fold_remove_deletes_the_check() {
    let folded = wake_check::fold(vec![
        add("aa", "nuc-online", 1, "ping -c1 nuc"),
        event("bb", EventKind::Remove, "nuc-online", 2),
    ]);
    assert!(folded.checks.is_empty());
    assert!(
        folded.orphan_events.is_empty(),
        "a remove of a known add is not an orphan"
    );
    // A re-add after the remove is active again.
    let folded = wake_check::fold(vec![
        add("aa", "nuc-online", 1, "ping -c1 nuc"),
        event("bb", EventKind::Remove, "nuc-online", 2),
        add("cc", "nuc-online", 3, "ping -c1 nuc-v2"),
    ]);
    assert_eq!(
        names(&folded),
        vec![("nuc-online".to_string(), "ping -c1 nuc-v2".to_string())]
    );
    // A remove that predates the add (out of order input) deletes nothing.
    let folded = wake_check::fold(vec![
        add("aa", "nuc-online", 10, "ping -c1 nuc"),
        event("bb", EventKind::Remove, "nuc-online", 2),
    ]);
    assert_eq!(folded.checks.len(), 1, "{folded:?}");
}

#[test]
fn fold_remove_without_add_is_an_orphan() {
    let folded = wake_check::fold(vec![event("bb", EventKind::Remove, "ghost", 2)]);
    assert!(folded.checks.is_empty());
    assert_eq!(folded.orphan_events.len(), 1);
    assert_eq!(folded.orphan_events[0].id, "bb");
}

#[test]
fn fold_unknown_kind_changes_nothing() {
    // An event of a kind this version does not know is kept in the history and never
    // removes the check, replaces its fields, or counts as its last activity.
    let mut unknown = event("bb", EventKind::Add, "nuc-online", 5);
    unknown.kind = EventKind::Unknown;
    unknown.probe = Some("hostile overwrite".to_string());
    let folded = wake_check::fold(vec![add("aa", "nuc-online", 1, "ping -c1 nuc"), unknown]);
    assert_eq!(
        names(&folded),
        vec![("nuc-online".to_string(), "ping -c1 nuc".to_string())]
    );
    // The unknown event stays in the history, where a newer cort can still read it.
    assert_eq!(folded.checks[0].events.len(), 2, "{folded:?}");
    assert_eq!(folded.checks[0].add.id, "aa");
    assert_eq!(folded.checks[0].last_activity, "1");
}

#[test]
fn fold_add_without_a_name_is_an_orphan() {
    let mut nameless = add("aa", "x", 1, "probe");
    nameless.check = None;
    let folded = wake_check::fold(vec![nameless]);
    assert!(folded.checks.is_empty());
    assert_eq!(folded.orphan_events.len(), 1);
}

#[test]
fn kind_name_round_trip() {
    assert_eq!(wake_check::kind_name(EventKind::Add), "add");
    assert_eq!(wake_check::kind_name(EventKind::Remove), "remove");
    assert_eq!(wake_check::kind_name(EventKind::Unknown), "unknown");
}

#[test]
fn parse_event_reads_a_stored_add() {
    let body = serde_json::to_string(&add("aa", "nuc-online", 7, "ping -c1 nuc")).unwrap();
    let parsed = wake_check::parse_event(&body).unwrap();
    assert_eq!(parsed.kind, EventKind::Add);
    assert_eq!(parsed.check.as_deref(), Some("nuc-online"));
    assert_eq!(parsed.probe.as_deref(), Some("ping -c1 nuc"));
    assert_eq!(parsed.recorded_at, "7");
    assert_eq!(parsed.recorded_machine.as_deref(), Some("testmachine"));
}

#[test]
fn parse_event_is_lenient_on_an_unknown_kind() {
    // A kind written by a newer cort: the row parses as Unknown, keeps the strings it
    // carries, and never fails an older reader.
    let body = r#"{"id":"ff","kind":"pause","check":"nuc-online","until":"2030-01-01",
        "probe":{"nested":true},"recorded_at":"9","recorded_machine":"other","harness":"codex"}"#;
    let parsed = wake_check::parse_event(body).unwrap();
    assert_eq!(parsed.kind, EventKind::Unknown);
    assert_eq!(parsed.id, "ff");
    assert_eq!(parsed.check.as_deref(), Some("nuc-online"));
    assert_eq!(
        parsed.probe, None,
        "a non-string field of an unknown kind reads as absent"
    );
    assert_eq!(parsed.recorded_at, "9");
    assert_eq!(parsed.recorded_machine.as_deref(), Some("other"));
    assert_eq!(parsed.harness.as_deref(), Some("codex"));
}

#[test]
fn parse_event_refuses_rows_that_are_not_events() {
    for bad in ["", "not json", "[]", "{\"kind\":\"add\"}", "{\"id\":\"x\"}"] {
        assert!(
            wake_check::parse_event(bad).is_err(),
            "{bad:?} must not parse"
        );
    }
    // A known kind whose fields do not parse is an error, not a lenient row.
    let bad = r#"{"id":"x","kind":"add","check":123,"recorded_at":"1"}"#;
    assert!(wake_check::parse_event(bad).is_err());
}

#[test]
fn name_pattern() {
    for good in [
        "a",
        "0",
        "a-b",
        "nuc-online",
        "check2",
        &"a".repeat(40),
        "a234567890123456789012345678901234567890",
    ] {
        assert!(wake_check::valid_name(good), "{good:?} must be valid");
    }
    for bad in [
        "",
        "-a",
        "_a",
        "A",
        "Nuc-online",
        "a_b",
        "a.b",
        "a b",
        "é",
        &"a".repeat(41)[..],
    ] {
        assert!(!wake_check::valid_name(bad), "{bad:?} must be invalid");
    }
}

fn validate(
    name: &str,
    probe: &str,
    expect: Option<&str>,
    if_missing: Option<&str>,
    seat: Option<&str>,
) -> Result<(), String> {
    wake_check::validate_add(name, probe, expect, if_missing, seat)
}

#[test]
fn validate_add_accepts_a_good_check() {
    validate(
        "nuc-online",
        "ping -c1 nuc.local",
        Some("bytes from"),
        Some("start the NUC"),
        Some("nuc/main"),
    )
    .unwrap();
    validate("bare", "true", None, None, None).unwrap();
}

#[test]
fn validate_add_refuses_a_bad_name() {
    let err = validate("Bad Name", "true", None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_name_invalid"), "{err}");
    let err = validate("", "true", None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_name_invalid"), "{err}");
    let err = validate(&"a".repeat(41), "true", None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_name_invalid"), "{err}");
}

#[test]
fn validate_add_requires_a_probe() {
    let err = validate("ok-name", "", None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_probe_empty"), "{err}");
    let err = validate("ok-name", "   ", None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_probe_empty"), "{err}");
}

#[test]
fn validate_add_checks_the_expect_regex() {
    for bad in ["([", "*start", "(?P<n", "a{", "\\", "[z-a]"] {
        let err = validate("ok-name", "true", Some(bad), None, None).unwrap_err();
        assert!(
            err.starts_with("wake_check_expect_invalid"),
            "{bad:?}: {err}"
        );
    }
    for good in ["", "bytes from", "^ok$", "hel+o", "(a|b)*c", "ünicode"] {
        validate("ok-name", "true", Some(good), None, None).unwrap();
    }
}

#[test]
fn validate_add_bounds_texts() {
    let err = validate("ok-name", &"x".repeat(601), None, None, None).unwrap_err();
    assert!(err.starts_with("wake_check_too_long"), "{err}");
    let err = validate("ok-name", "true", Some(&"x".repeat(301)), None, None).unwrap_err();
    assert!(err.starts_with("wake_check_too_long"), "{err}");
    let err = validate("ok-name", "true", None, Some(&"x".repeat(301)), None).unwrap_err();
    assert!(err.starts_with("wake_check_too_long"), "{err}");
    for (probe, expect, if_missing) in [
        ("ping\tnuc", None, None),
        ("ping\nnuc", None, None),
        ("true", Some("ok\t"), None),
        ("true", None, Some("start\u{7}nuc")),
    ] {
        let err = validate("ok-name", probe, expect, if_missing, None).unwrap_err();
        assert!(
            err.starts_with("wake_check_control_chars"),
            "{probe:?} {expect:?} {if_missing:?}: {err}"
        );
    }
}

#[test]
fn validate_add_checks_the_seat_shape() {
    for bad in ["", "nuc", "nuc/", "/main", "nuc/main:window"] {
        let err = validate("ok-name", "true", None, None, Some(bad)).unwrap_err();
        assert!(err.starts_with("wake_check_seat_invalid"), "{bad:?}: {err}");
    }
    let err = validate("ok-name", "true", None, None, Some("nuc/ma\tin")).unwrap_err();
    assert!(err.starts_with("wake_check_control_chars"), "{err}");
    let long = format!("nuc/{}", "s".repeat(200));
    let err = validate("ok-name", "true", None, None, Some(&long)).unwrap_err();
    assert!(err.starts_with("wake_check_too_long"), "{err}");
    for good in ["nuc/main", "NUC-11/my session", "nuc/a/b"] {
        validate("ok-name", "true", None, None, Some(good)).unwrap();
    }
}

#[test]
fn a_check_goes_to_this_seat_unless_told_otherwise() {
    let here = || Some("nuc/main".to_string());
    assert_eq!(
        wake_check::target_seat(None, false, here),
        Ok(Some("nuc/main".into()))
    );
    // An explicit answer never asks tmux.
    let never = || panic!("asked for this session's seat");
    assert_eq!(
        wake_check::target_seat(Some("gpu/dev".into()), false, never),
        Ok(Some("gpu/dev".into()))
    );
    assert_eq!(wake_check::target_seat(None, true, never), Ok(None));
    // Outside tmux with neither flag there is nothing to bind to.
    let err = wake_check::target_seat(None, false, || None).unwrap_err();
    assert!(err.starts_with("wake_check_no_seat"), "{err}");
    assert!(
        err.contains("--seat") && err.contains("--anywhere"),
        "{err}"
    );
}

#[test]
fn a_check_applies_by_its_seat_and_a_role_alone_applies_nowhere() {
    let applies = |seat: Option<&str>, role: Option<&str>, here: Option<&str>| {
        let mut event = add("aa", "nuc-online", 1, "true");
        event.seat = seat.map(str::to_string);
        event.role = role.map(str::to_string);
        wake_check::fold(vec![event]).checks[0].applies_to(here)
    };
    // Exactly this seat, never a prefix, another host, or a session outside tmux.
    assert!(applies(Some("nuc/main"), None, Some("nuc/main")));
    for elsewhere in [
        Some("nuc/main2"),
        Some("nuc/mai"),
        Some("gpu/main"),
        Some("NUC/main"),
        None,
    ] {
        assert!(!applies(Some("nuc/main"), None, elsewhere), "{elsewhere:?}");
    }
    // A row with neither keeps its old meaning: everywhere.
    assert!(applies(None, None, Some("nuc/main")));
    assert!(applies(None, None, None));
    // An old role row runs nowhere until it is bound.
    assert!(!applies(None, Some("coordinator"), Some("nuc/main")));
    assert!(!applies(None, Some("coordinator"), None));
}

/// The event as cort declared it before `seat` existed: an installed older version reads a new
/// row with this shape.
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct EventBeforeSeat {
    id: String,
    kind: EventKind,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    probe: Option<String>,
    #[serde(default)]
    role: Option<String>,
    recorded_at: String,
}

#[test]
fn an_older_cort_reads_a_row_with_a_seat_and_old_rows_gain_no_seat() {
    let mut bound = add("aa", "nuc-online", 1, "ping -c1 nuc");
    bound.seat = Some("nuc/main".into());
    let body = serde_json::to_string(&bound).unwrap();
    let old: EventBeforeSeat = serde_json::from_str(&body).unwrap();
    assert_eq!(old.kind, EventKind::Add);
    assert_eq!(old.probe.as_deref(), Some("ping -c1 nuc"));
    assert_eq!(old.role, None);
    assert_eq!(wake_check::parse_event(&body).unwrap(), bound);
    // A row an older cort wrote has no seat, and a row without one is written without the key.
    let legacy = r#"{"id":"bb","kind":"add","check":"c","probe":"true","role":"coordinator","recorded_at":"1"}"#;
    let parsed = wake_check::parse_event(legacy).unwrap();
    assert_eq!(parsed.seat, None);
    assert_eq!(parsed.role.as_deref(), Some("coordinator"));
    let plain = serde_json::to_string(&add("cc", "c", 1, "true")).unwrap();
    assert!(!plain.contains("seat"), "{plain}");
}
