//! Tests for the pure handoff core (`cort::handoff`), against pinned `now`s. Every expiry
//! boundary test derives its instant from the local zone.

use cort::handoff::*;

/// The adoption rule that ships lives in wake (it also filters a live or stale holder's in-flight
/// items); with no holder it is the plain rule these tests pin.
fn adoption(handoffs: &Handoffs, role: &str, current_session: &str) -> Adoption {
    cort::wake::filtered_adoption(handoffs, role, current_session, None).0
}

/// Midnight of `YYYY-MM-DD` read as UTC, in ns since the epoch (Howard Hinnant's
/// `days_from_civil`, a test-side copy of the core's private helper).
fn naive_utc_ns(date: &str) -> i128 {
    let b = date.as_bytes();
    let num = |at: usize| i128::from((b[at] - b'0') * 10 + (b[at + 1] - b'0'));
    let (y, m, d) = (num(0) * 100 + num(2), num(5), num(8));
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) * 86_400_000_000_000
}

/// 2026-12-09T00:00Z (= `naive_utc_ns("2026-12-09")`), a `now` inside December 2026.
const NOW: i128 = 1_796_774_400 * 1_000_000_000;

fn ev(id: &str, kind: EventKind, at: i128) -> HandoffEvent {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "kind": kind,
        "recorded_at": at.to_string(),
    }))
    .unwrap()
}

fn with_role_session(mut event: HandoffEvent, role: &str, session: &str) -> HandoffEvent {
    event.role = Some(role.into());
    event.session = Some(session.into());
    event
}

fn item(text: &str) -> HandoffItem {
    HandoffItem {
        text: text.into(),
        probe: None,
        until: None,
        status: None,
        why: None,
    }
}

fn snap(id: &str, role: &str, session: &str, at: i128, items: &[HandoffItem]) -> HandoffEvent {
    let mut event = with_role_session(ev(id, EventKind::Snap, at), role, session);
    event.items = Some(items.to_vec());
    event
}

fn sleep(id: &str, role: &str, session: &str, at: i128, items: &[(&str, &str)]) -> HandoffEvent {
    let mut event = with_role_session(ev(id, EventKind::Sleep, at), role, session);
    event.items = Some(
        items
            .iter()
            .map(|(text, status)| {
                let mut i = item(text);
                i.status = Some(status.to_string());
                i
            })
            .collect(),
    );
    event
}

fn adopt(id: &str, session: &str, target: &str, at: i128) -> HandoffEvent {
    let mut event = ev(id, EventKind::Adopt, at);
    event.session = Some(session.into());
    event.item = Some(target.into());
    event
}

fn drop_event(id: &str, target: &str, at: i128) -> HandoffEvent {
    let mut event = ev(id, EventKind::Drop, at);
    event.item = Some(target.into());
    event
}

fn open_count(events: Vec<HandoffEvent>) -> usize {
    fold(events, NOW)
        .items
        .iter()
        .filter(|item| item.state == ItemState::Open)
        .count()
}

#[test]
fn duplicate_events_are_folded_once_before_adoption() {
    let s = sleep("aaaa000000000001", "r", "s1", 100, &[("work", "unhandled")]);
    let a = adopt("bbbb000000000001", "s2", "aaaa000000000001:0", 200);
    let folded = fold(vec![s.clone(), s, a.clone(), a], NOW);
    assert_eq!(folded.items.len(), 1);
    assert_eq!(folded.items[0].state, ItemState::Adopted);
    assert!(folded.orphan_events.is_empty());
}

#[test]
fn today_is_accepted_and_expires_at_next_local_midnight() {
    let mut i = item("work");
    i.until = Some("2026-12-09".into());
    let expiry = until_expiry_ns("2026-12-09").unwrap();
    let today = expiry - 1;
    validate_until_not_past(&[i.clone()], today).unwrap();
    assert!(validate_until_not_past(&[i.clone()], expiry).is_err());
    let s = snap("aaaa000000000001", "r", "s", 1, &[i]);
    assert_eq!(fold(vec![s.clone()], today).items[0].state, ItemState::Open);
    assert_eq!(fold(vec![s], expiry).items[0].state, ItemState::Expired);
}

#[test]
fn a_later_snap_replaces_the_earlier_one() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("re-read §5"), item("gate")],
        ),
        snap(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[item("write the report")],
        ),
    ];
    let folded = fold(events, NOW);
    // Only the last snap's items exist; the earlier snap's are replaced, not merged.
    assert_eq!(folded.items.len(), 1);
    assert_eq!(folded.items[0].id, "aaaa000000000002:0");
    assert_eq!(folded.items[0].text, "write the report");
    // An adopt naming the replaced snap's item finds nothing: it is an orphan.
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("re-read §5")],
        ),
        snap(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[item("write the report")],
        ),
        adopt("aaaa000000000003", "s2", "aaaa000000000001:0", 300),
    ];
    let folded = fold(events, NOW);
    assert_eq!(folded.items[0].state, ItemState::Open);
    assert_eq!(folded.orphan_events.len(), 1);
    assert_eq!(folded.orphan_events[0].id, "aaaa000000000003");
}

#[test]
fn a_zero_item_snap_carries_the_previous_items_forward() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("re-read §5"), item("gate")],
        ),
        snap("aaaa000000000002", "integrator", "s1", 200, &[]),
    ];
    let folded = fold(events, NOW);
    // The carried items keep the ids of the snap that wrote them.
    assert_eq!(
        folded
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["aaaa000000000001:0", "aaaa000000000001:1"]
    );
    assert!(folded
        .items
        .iter()
        .all(|item| item.state == ItemState::Open));
    let brief = continuation(&folded, "s1").unwrap();
    assert_eq!(brief.event, "aaaa000000000002");
    assert_eq!(brief.carried_from.as_deref(), Some("aaaa000000000001"));
    assert_eq!(brief.items.len(), 2);
    // A second zero-item snap carries the same items again. `carried_from` names the snap that
    // WROTE them (the original), not the intermediate zero-item snap, so it resolves as an
    // item id's event.
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("re-read §5")],
        ),
        snap("aaaa000000000002", "integrator", "s1", 200, &[]),
        snap("aaaa000000000003", "integrator", "s1", 300, &[]),
    ];
    let folded = fold(events, NOW);
    assert_eq!(folded.items[0].id, "aaaa000000000001:0");
    let brief = continuation(&folded, "s1").unwrap();
    assert_eq!(brief.carried_from.as_deref(), Some("aaaa000000000001"));
    // A first snap with no items carries nothing.
    let folded = fold(
        vec![snap("aaaa000000000004", "integrator", "s9", 100, &[])],
        NOW,
    );
    assert!(folded.items.is_empty());
    assert_eq!(continuation(&folded, "s9").unwrap().carried_from, None);
}

#[test]
fn sleep_statuses_decide_open_and_closed() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[
                item("done item"),
                item("handed item"),
                item("abandoned item"),
                item("unhandled item"),
            ],
        ),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[
                ("done item", "done"),
                ("handed item", "handed_over"),
                ("abandoned item", "abandoned"),
                ("unhandled item", "unhandled"),
            ],
        ),
    ];
    let folded = fold(events, NOW);
    // The sleep's items, under the sleep's ids; the snap's are replaced.
    assert_eq!(folded.items.len(), 4);
    let by_id = |id: &str| {
        folded
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap_or_else(|| panic!("missing {id}"))
            .clone()
    };
    assert_eq!(by_id("aaaa000000000002:0").state, ItemState::Done);
    assert_eq!(by_id("aaaa000000000002:1").state, ItemState::Open);
    assert_eq!(
        by_id("aaaa000000000002:1").status.as_deref(),
        Some("handed_over")
    );
    assert_eq!(by_id("aaaa000000000002:2").state, ItemState::Abandoned);
    assert_eq!(by_id("aaaa000000000002:3").state, ItemState::Open);
    assert_eq!(
        by_id("aaaa000000000002:3").status.as_deref(),
        Some("unhandled")
    );
    // The session slept: its state says so, and the snap before the sleep belongs to an
    // earlier epoch -- there is no effective snap to continue from.
    let session = folded.sessions.iter().find(|s| s.session == "s1").unwrap();
    assert!(session.slept);
    assert!(session.snapped);
    assert!(session.last_snap.is_none());
}

#[test]
fn a_session_without_a_sleep_is_a_crash_and_stays_open() {
    let events = vec![snap(
        "aaaa000000000001",
        "integrator",
        "s1",
        100,
        &[item("finish the gate")],
    )];
    let folded = fold(events, NOW);
    assert_eq!(
        open_count(vec![snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("finish the gate")]
        )]),
        1
    );
    let crash = &folded.items[0];
    assert_eq!(crash.state, ItemState::Open);
    assert_eq!(crash.status, None);
    assert_eq!(crash.role, "integrator");
    assert_eq!(crash.session, "s1");
    let session = folded.sessions.iter().find(|s| s.session == "s1").unwrap();
    assert!(!session.slept);
    // A sleep with no items is still a sleep: the session ended with nothing handed over.
    let folded = fold(
        vec![
            snap(
                "aaaa000000000001",
                "integrator",
                "s1",
                100,
                &[item("finish the gate")],
            ),
            sleep("aaaa000000000002", "integrator", "s1", 200, &[]),
        ],
        NOW,
    );
    assert!(folded.items.is_empty());
    assert!(
        folded
            .sessions
            .iter()
            .find(|s| s.session == "s1")
            .unwrap()
            .slept
    );
}

#[test]
fn adopt_and_drop_close_open_items() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("finish the gate"), item("re-read §5")],
        ),
        adopt("aaaa000000000002", "s2", "aaaa000000000001:0", 200),
        drop_event("aaaa000000000003", "aaaa000000000001:1", 300),
    ];
    let folded = fold(events, NOW);
    assert!(
        folded
            .items
            .iter()
            .all(|item| item.state != ItemState::Open),
        "{:?}",
        folded.items
    );
    let adopted = folded
        .items
        .iter()
        .find(|i| i.id == "aaaa000000000001:0")
        .unwrap();
    assert_eq!(adopted.state, ItemState::Adopted);
    assert_eq!(adopted.adopted_by.as_deref(), Some("s2"));
    let dropped = folded
        .items
        .iter()
        .find(|i| i.id == "aaaa000000000001:1")
        .unwrap();
    assert_eq!(dropped.state, ItemState::Dropped);
    // A second drop of the same item changes nothing and is kept as an orphan.
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("finish the gate")],
        ),
        drop_event("aaaa000000000002", "aaaa000000000001:0", 200),
        drop_event("aaaa000000000003", "aaaa000000000001:0", 300),
    ];
    let folded = fold(events, NOW);
    assert_eq!(folded.items[0].state, ItemState::Dropped);
    assert_eq!(folded.orphan_events.len(), 1);
    // A drop's why is the last word on the item.
    let mut drop_with_why = drop_event("aaaa000000000002", "aaaa000000000001:0", 200);
    drop_with_why.why = Some("moot after the audit".into());
    let folded = fold(
        vec![
            snap(
                "aaaa000000000001",
                "integrator",
                "s1",
                100,
                &[item("finish the gate")],
            ),
            drop_with_why,
        ],
        NOW,
    );
    assert_eq!(folded.items[0].why.as_deref(), Some("moot after the audit"));
}

#[test]
fn a_second_adopt_by_another_session_is_a_conflict_first_wins() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("finish the gate")],
        ),
        adopt("aaaa000000000002", "s2", "aaaa000000000001:0", 200),
        adopt("aaaa000000000003", "s3", "aaaa000000000001:0", 300),
        adopt("aaaa000000000004", "s2", "aaaa000000000001:0", 400),
    ];
    let folded = fold(events, NOW);
    let item = &folded.items[0];
    assert_eq!(item.state, ItemState::Adopted);
    assert_eq!(item.adopted_by.as_deref(), Some("s2"));
    // Only the other session's adopt is a conflict; the same session adopting again is not.
    assert_eq!(item.adopt_conflicts.len(), 1);
    assert_eq!(item.adopt_conflicts[0].session, "s3");
    assert_eq!(item.adopt_conflicts[0].event, "aaaa000000000003");
}

#[test]
fn items_past_their_until_expire() {
    let mut old = item("expired work");
    old.until = Some("2026-12-05".into());
    let mut future = item("live work");
    future.until = Some("2026-12-20".into());
    let mut text = item("free text until");
    text.until = Some("after the audit".into());
    let events = vec![snap(
        "aaaa000000000001",
        "integrator",
        "s1",
        100,
        &[old, future, text],
    )];
    let folded = fold(events, NOW);
    assert_eq!(folded.items[0].state, ItemState::Expired);
    assert_eq!(folded.items[1].state, ItemState::Open);
    assert_eq!(folded.items[2].state, ItemState::Open);
    // An item adopted or dropped before its day ended keeps that state.
    let mut old = item("expired work");
    old.until = Some("2026-12-05".into());
    let events = vec![
        snap("aaaa000000000001", "integrator", "s1", 100, &[old]),
        adopt("aaaa000000000002", "s2", "aaaa000000000001:0", 200),
    ];
    let folded = fold(events, NOW);
    assert_eq!(folded.items[0].state, ItemState::Adopted);
}

#[test]
fn until_expiry_ns_reads_only_real_dates() {
    // Any zone on earth puts the end of 2026-12-05's local day inside 12-05..=12-07 UTC.
    let expiry = until_expiry_ns("2026-12-05").unwrap();
    assert!(expiry > naive_utc_ns("2026-12-05"));
    assert!(expiry <= naive_utc_ns("2026-12-07"));
    assert!(until_expiry_ns("after the audit").is_none());
    assert!(until_expiry_ns("2026-02-30").is_none());
    assert!(until_expiry_ns("2026-13-01").is_none());
    assert!(until_expiry_ns("2026-12-5").is_none());
    assert!(until_expiry_ns("").is_none());
    // A leap day is a real date.
    assert!(until_expiry_ns("2028-02-29").is_some());
    assert!(until_expiry_ns("2027-02-29").is_none());
}

#[test]
fn unknown_kinds_are_read_leniently_and_change_nothing() {
    let body = r#"{"id":"aaaa0000000000ff","kind":"renew","role":"integrator","session":"s1","host":"nuc","items":[{"text":"x"}],"recorded_at":"100","harness":"claude-code"}"#;
    let event = parse_event(body).unwrap();
    assert_eq!(event.kind, EventKind::Unknown);
    assert_eq!(event.id, "aaaa0000000000ff");
    assert_eq!(event.role.as_deref(), Some("integrator"));
    // Well-shaped items of an unknown kind parse and are kept on the event; the fold ignores
    // them either way. A body whose shape the typed parse cannot take keeps only its strings.
    let mishapen = parse_event(
        r#"{"id":"aaaa0000000000fe","kind":"renew","items":[{"text":42}],"recorded_at":"100"}"#,
    )
    .unwrap();
    assert_eq!(mishapen.kind, EventKind::Unknown);
    assert_eq!(mishapen.items, None);
    let folded = fold(
        vec![
            event,
            mishapen,
            snap(
                "aaaa000000000001",
                "integrator",
                "s1",
                100,
                &[item("finish the gate")],
            ),
        ],
        NOW,
    );
    assert_eq!(folded.items.len(), 1);
    assert_eq!(folded.unknown_events.len(), 2);
    // A known kind whose fields do not parse, or that misses the fields its fold needs, is an
    // error; so is a body that is not JSON at all.
    assert!(
        parse_event(r#"{"id":"x1","kind":"snap","items":[{"text":"a"}],"recorded_at":"1"}"#)
            .unwrap_err()
            .starts_with("handoff_missing_field: snap x1 needs role")
    );
    assert!(parse_event(
        r#"{"id":"x1","kind":"snap","role":"r","session":"s","items":"nope","recorded_at":"1"}"#
    )
    .is_err());
    assert!(parse_event("not json").is_err());
    // A kind this version knows, spelled exactly, parses back.
    let known =
        serde_json::to_string(&snap("aaaa000000000009", "r", "s", 5, &[item("t")])).unwrap();
    assert_eq!(parse_event(&known).unwrap().kind, EventKind::Snap);
}

#[test]
fn write_bounds_refuse_over_the_limits() {
    let ok = item(&"x".repeat(300));
    validate_items(false, &[ok]).unwrap();
    let mut long = item(&"x".repeat(301));
    assert!(validate_items(false, &[long.clone()])
        .unwrap_err()
        .starts_with("handoff_item_too_long: item 0 text exceeds 300 bytes"));
    // Bytes, not characters: 150 four-byte characters are 600 bytes.
    long.text = "界".repeat(150);
    assert!(validate_items(false, &[long]).is_err());
    let many: Vec<HandoffItem> = (0..21).map(|i| item(&format!("item {i}"))).collect();
    assert!(validate_items(false, &many)
        .unwrap_err()
        .starts_with("handoff_too_many_items: 21 items exceeds 20"));
    validate_items(
        false,
        &(0..20)
            .map(|i| item(&format!("item {i}")))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let mut why = item("t");
    why.why = Some("y".repeat(201));
    assert!(validate_items(true, &[why.clone()])
        .unwrap_err()
        .starts_with("handoff_why_too_long: item 0 why exceeds 200 bytes"));
    why.why = Some("y".repeat(200));
    why.status = Some("done".into());
    validate_items(true, &[why]).unwrap();
    let mut probe = item("t");
    probe.probe = Some("c".repeat(301));
    assert!(validate_items(false, &[probe])
        .unwrap_err()
        .starts_with("handoff_probe_too_long"));
    let mut until = item("t");
    until.until = Some("u".repeat(101));
    assert!(validate_items(false, &[until])
        .unwrap_err()
        .starts_with("handoff_until_too_long"));
    let mut control = item("a\nb");
    assert!(validate_items(false, &[control.clone()])
        .unwrap_err()
        .starts_with("handoff_control_chars"));
    control.text = "clean".into();
    validate_items(false, &[control]).unwrap();
    assert!(validate_items(false, &[item("  ")])
        .unwrap_err()
        .starts_with("handoff_item_empty"));
    // Statuses: a sleep needs one of the four words per item; a snap may not carry one.
    let mut statusless = item("t");
    assert!(validate_items(true, &[statusless.clone()])
        .unwrap_err()
        .starts_with("handoff_status_required: item 0"));
    statusless.status = Some("lost".into());
    assert!(validate_items(true, &[statusless.clone()])
        .unwrap_err()
        .starts_with("handoff_status_invalid: lost"));
    statusless.status = Some("unhandled".into());
    validate_items(true, &[statusless.clone()]).unwrap();
    assert!(validate_items(false, &[statusless])
        .unwrap_err()
        .starts_with("handoff_status_unexpected"));
    validate_why(&"y".repeat(200)).unwrap();
    assert!(validate_why(&"y".repeat(201)).is_err());
    validate_role_session("integrator", "s1").unwrap();
    assert!(validate_role_session("", "s1")
        .unwrap_err()
        .starts_with("handoff_role_empty"));
    assert!(validate_role_session("r", "")
        .unwrap_err()
        .starts_with("handoff_session_empty"));
}

#[test]
fn resolve_item_takes_a_unique_prefix_and_an_index() {
    let events = vec![
        snap(
            "aaaabbbb00000001",
            "integrator",
            "s1",
            100,
            &[item("finish the gate"), item("re-read §5")],
        ),
        snap(
            "aaaacccc00000001",
            "integrator",
            "s2",
            100,
            &[item("other work")],
        ),
        // Two events sharing an 8-character prefix make that prefix ambiguous.
        snap(
            "dddddddd00000001",
            "reviewer",
            "s3",
            100,
            &[item("first twin")],
        ),
        snap(
            "dddddddd00000002",
            "reviewer",
            "s4",
            100,
            &[item("second twin")],
        ),
    ];
    let folded = fold(events, NOW);
    let item = resolve_item(&folded, "aaaabbbb:1").unwrap();
    assert_eq!(item.text, "re-read §5");
    let item = resolve_item(&folded, "aaaabbbb00000001:0").unwrap();
    assert_eq!(item.text, "finish the gate");
    // A prefix both twins share is ambiguous; a short one is refused; a missing index or a
    // prefix without an index does not resolve.
    assert!(resolve_item(&folded, "dddddddd:0")
        .unwrap_err()
        .starts_with("handoff_id_ambiguous"));
    assert!(resolve_item(&folded, "aaaa:0")
        .unwrap_err()
        .starts_with("handoff_id_too_short"));
    assert!(resolve_item(&folded, "aaaabbb:0")
        .unwrap_err()
        .contains("handoff_id_too_short"));
    assert!(resolve_item(&folded, "aaaabbbb0000000z:0")
        .unwrap_err()
        .starts_with("handoff_not_found"));
    assert!(resolve_item(&folded, "aaaabbbb:9")
        .unwrap_err()
        .starts_with("handoff_not_found"));
    assert!(resolve_item(&folded, "aaaabbbb")
        .unwrap_err()
        .starts_with("handoff_id_invalid"));
    // A longer prefix of the twins resolves; one of only one event resolves too.
    assert_eq!(
        resolve_item(&folded, "dddddddd00000002:0").unwrap().text,
        "second twin"
    );
    assert_eq!(
        resolve_item(&folded, "aaaacccc:0").unwrap().text,
        "other work"
    );
}

#[test]
fn continuation_and_adoption_answer_the_wake_questions() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("old work")],
        ),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            150,
            &[("old work", "done")],
        ),
        // s2 crashed: its snap items stay open.
        snap(
            "aaaa000000000003",
            "integrator",
            "s2",
            200,
            &[item("finish the gate"), item("re-read §5")],
        ),
        // s3 handed its item over.
        snap(
            "aaaa000000000004",
            "integrator",
            "s3",
            250,
            &[item("watch the fleet")],
        ),
        sleep(
            "aaaa000000000005",
            "integrator",
            "s3",
            300,
            &[("watch the fleet", "handed_over")],
        ),
        // Another role's crash contributes nothing to the integrator role.
        snap(
            "aaaa000000000006",
            "reviewer",
            "s4",
            260,
            &[item("review the PR")],
        ),
    ];
    let folded = fold(events, NOW);
    // Continuation: this session's own last snap, items in snap order.
    let brief = continuation(&folded, "s2").unwrap();
    assert_eq!(brief.event, "aaaa000000000003");
    assert_eq!(brief.items.len(), 2);
    assert_eq!(brief.items[0].text, "finish the gate");
    assert!(continuation(&folded, "no-such-session").is_none());
    // s1 slept: its last event is a sleep, so there is nothing to continue from.
    assert!(continuation(&folded, "s1").is_none());
    // Adoption: open items from other sessions on the role, oldest first.
    let take = adoption(&folded, "integrator", "s2");
    let texts: Vec<&str> = take.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["watch the fleet"]);
    // s2's own items are excluded; the reviewer role's crash is another role.
    // The most recent previous session on the role (s3) slept, so no ended-without-sleep note.
    assert_eq!(take.ended_without_sleep, None);
    // From a fresh session: s2's crash items are open too, oldest first (s2's snap at 200
    // before s3's sleep at 300). The note names only the most recent previous session, and
    // that one (s3, last snap at 250) slept, so there is no note even though s2 crashed --
    // s2's crash is visible in its items (no status word).
    let take = adoption(&folded, "integrator", "s-fresh");
    let texts: Vec<&str> = take.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["finish the gate", "re-read §5", "watch the fleet"]);
    assert_eq!(take.ended_without_sleep, None);
    // A role nobody snapped on answers empty.
    let take = adoption(&folded, "coordinator", "s2");
    assert!(take.items.is_empty());
    assert_eq!(take.ended_without_sleep, None);
    // The note appears when the most recent previous session is the one that crashed.
    let events = vec![
        sleep(
            "aaaa000000000010",
            "integrator",
            "s6",
            100,
            &[("older handover", "handed_over")],
        ),
        snap(
            "aaaa000000000011",
            "integrator",
            "s5",
            400,
            &[item("crashed work")],
        ),
    ];
    let folded = fold(events, NOW);
    let take = adoption(&folded, "integrator", "s-fresh");
    assert_eq!(take.ended_without_sleep.as_deref(), Some("400"));
}

#[test]
fn items_are_ordered_by_their_event_time() {
    let events = vec![
        snap(
            "aaaa000000000003",
            "integrator",
            "s2",
            300,
            &[item("third")],
        ),
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("first")],
        ),
        snap(
            "aaaa000000000002",
            "integrator",
            "s3",
            200,
            &[item("second")],
        ),
    ];
    let folded = fold(events, NOW);
    let texts: Vec<&str> = folded.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["first", "second", "third"]);
    // Sessions sort by their last activity.
    let sessions: Vec<&str> = folded.sessions.iter().map(|s| s.session.as_str()).collect();
    assert_eq!(sessions, ["s1", "s3", "s2"]);
}

fn ids(folded: &Handoffs, state: ItemState) -> Vec<String> {
    folded
        .items
        .iter()
        .filter(|item| item.state == state)
        .map(|item| item.id.clone())
        .collect()
}

/// Claude Code `--resume` reuses the session id: snap1[A,B] -> sleep2(A done, B handed_over) ->
/// snap3(). The zero-item snap right after the sleep carries nothing (it must not resurrect the
/// first epoch's snap items and bury the sleep's), B stays open as `sleep2:1`, A stays closed.
#[test]
fn a_zero_item_snap_after_a_sleep_carries_nothing_and_the_handover_stays_open() {
    let first = snap(
        "aaaa000000000001",
        "integrator",
        "s1",
        100,
        &[item("A"), item("B")],
    );
    let slept = sleep(
        "aaaa000000000002",
        "integrator",
        "s1",
        200,
        &[("A", "done"), ("B", "handed_over")],
    );
    let resumed = snap("aaaa000000000003", "integrator", "s1", 300, &[]);
    let folded = fold(vec![first, slept, resumed], NOW);
    assert_eq!(ids(&folded, ItemState::Open), ["aaaa000000000002:1"]);
    assert_eq!(ids(&folded, ItemState::Done), ["aaaa000000000002:0"]);
    // The snap items of the first epoch are gone, not carried: no `…01:n` item exists.
    assert!(folded
        .items
        .iter()
        .all(|i| !i.id.starts_with("aaaa000000000001")));
    // The session is live again: not slept, its effective snap is the empty one.
    let session = folded.sessions.iter().find(|s| s.session == "s1").unwrap();
    assert!(!session.slept);
    let last = session.last_snap.as_ref().unwrap();
    assert_eq!(last.event, "aaaa000000000003");
    assert!(last.items.is_empty());
    assert_eq!(last.carried_from, None);
}

#[test]
fn a_snap_with_items_after_a_sleep_is_a_new_epoch_beside_the_handover() {
    let events = vec![
        snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[item("A"), item("B")],
        ),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[("A", "done"), ("B", "handed_over")],
        ),
        snap("aaaa000000000003", "integrator", "s1", 300, &[item("C")]),
    ];
    let folded = fold(events, NOW);
    // B (the old handover) and C (the new epoch's crash reading) are both open.
    assert_eq!(
        ids(&folded, ItemState::Open),
        ["aaaa000000000002:1", "aaaa000000000003:0"]
    );
    assert_eq!(ids(&folded, ItemState::Done), ["aaaa000000000002:0"]);
    // A later zero-item snap in the new epoch carries C, not the first epoch's items.
    let mut more = vec![snap("aaaa000000000004", "integrator", "s1", 400, &[])];
    more.extend([
        snap("aaaa000000000001", "integrator", "s1", 100, &[item("A")]),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[("A", "handed_over")],
        ),
        snap("aaaa000000000003", "integrator", "s1", 300, &[item("C")]),
    ]);
    let folded = fold(more, NOW);
    let brief = continuation(&folded, "s1").unwrap();
    assert_eq!(brief.carried_from.as_deref(), Some("aaaa000000000003"));
    assert_eq!(brief.items.len(), 1);
    assert_eq!(brief.items[0].text, "C");
}

#[test]
fn an_adopt_before_the_next_epochs_snap_stays_adopted_and_ids_never_change() {
    let events = vec![
        snap("aaaa000000000001", "integrator", "s1", 100, &[item("B")]),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[("B", "handed_over")],
        ),
        adopt("aaaa000000000003", "s2", "aaaa000000000002:0", 250),
        snap("aaaa000000000004", "integrator", "s1", 300, &[]),
    ];
    let folded = fold(events, NOW);
    let b = folded
        .items
        .iter()
        .find(|i| i.id == "aaaa000000000002:0")
        .unwrap();
    assert_eq!(b.state, ItemState::Adopted);
    assert_eq!(b.adopted_by.as_deref(), Some("s2"));
    assert!(folded.orphan_events.is_empty());
    // A drop before the snap likewise stays closed.
    let events = vec![
        snap("aaaa000000000001", "integrator", "s1", 100, &[item("B")]),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[("B", "unhandled")],
        ),
        drop_event("aaaa000000000003", "aaaa000000000002:0", 250),
        snap("aaaa000000000004", "integrator", "s1", 300, &[item("C")]),
    ];
    let folded = fold(events, NOW);
    assert_eq!(ids(&folded, ItemState::Dropped), ["aaaa000000000002:0"]);
    assert_eq!(ids(&folded, ItemState::Open), ["aaaa000000000004:0"]);
}

#[test]
fn two_sleeps_both_keep_their_handover_open_and_slept_means_the_last_event() {
    let events = vec![
        sleep(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[("first", "handed_over")],
        ),
        snap("aaaa000000000002", "integrator", "s1", 150, &[item("w")]),
        sleep(
            "aaaa000000000003",
            "integrator",
            "s1",
            200,
            &[("second", "unhandled")],
        ),
    ];
    let folded = fold(events, NOW);
    assert_eq!(
        ids(&folded, ItemState::Open),
        ["aaaa000000000001:0", "aaaa000000000003:0"]
    );
    let session = folded.sessions.iter().find(|s| s.session == "s1").unwrap();
    assert!(session.slept);
    assert!(session.last_snap.is_none());
}

#[test]
fn snap_items_never_carry_a_status() {
    let mut hand_written = item("sneaky");
    hand_written.status = Some("done".into());
    let mut abandoned = item("also sneaky");
    abandoned.status = Some("abandoned".into());
    let folded = fold(
        vec![snap(
            "aaaa000000000001",
            "integrator",
            "s1",
            100,
            &[hand_written, abandoned],
        )],
        NOW,
    );
    // The fold ignores the status: both are crash items, open, with no status word.
    assert_eq!(folded.items.len(), 2);
    for item in &folded.items {
        assert_eq!(item.state, ItemState::Open, "{}", item.id);
        assert_eq!(item.status, None, "{}", item.id);
        assert!(!item.from_sleep);
    }
}

#[test]
fn hook_helpers_follow_the_epochs() {
    let events = vec![
        snap("aaaa000000000001", "integrator", "s1", 100, &[item("A")]),
        sleep(
            "aaaa000000000002",
            "integrator",
            "s1",
            200,
            &[("A", "handed_over")],
        ),
    ];
    // Last event is a sleep: nothing to continue from.
    let folded = fold(events.clone(), NOW);
    assert!(continuation(&folded, "s1").is_none());
    // The resumed session gets back what it handed over...
    let take = adoption(&folded, "integrator", "s1");
    assert_eq!(
        take.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        ["aaaa000000000002:0"]
    );
    // ...and once it snaps again, continuation answers from the new epoch, the handover is
    // still adoptable, and its own current-epoch snap items are still excluded.
    let mut resumed = events;
    resumed.push(snap(
        "aaaa000000000003",
        "integrator",
        "s1",
        300,
        &[item("C")],
    ));
    let folded = fold(resumed, NOW);
    assert_eq!(continuation(&folded, "s1").unwrap().items[0].text, "C");
    let take = adoption(&folded, "integrator", "s1");
    assert_eq!(
        take.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        ["aaaa000000000002:0"]
    );
    // Another session sees both (C is s1's crash reading from its point of view).
    let take = adoption(&folded, "integrator", "s2");
    assert_eq!(take.items.len(), 2);
    // The session slept earlier and has since snapped: it is the one that ended without a
    // sleep from another session's view.
    assert_eq!(take.ended_without_sleep.as_deref(), Some("300"));
}

#[test]
fn identities_are_trimmed_bounded_and_clean() {
    assert_eq!(
        validate_role_session("  integrator ", " s1 ").unwrap(),
        ("integrator".to_string(), "s1".to_string())
    );
    assert!(validate_role_session(&"r".repeat(129), "s")
        .unwrap_err()
        .starts_with("handoff_role_too_long"));
    validate_role_session(&"r".repeat(128), &"s".repeat(128)).unwrap();
    assert!(validate_role_session("r", &"s".repeat(129))
        .unwrap_err()
        .starts_with("handoff_session_too_long"));
    assert!(validate_role_session("a\u{7}b", "s")
        .unwrap_err()
        .starts_with("handoff_control_chars"));
    assert!(validate_role_session("r", "a\nb")
        .unwrap_err()
        .starts_with("handoff_control_chars"));
    assert!(validate_role_session("r", "\ts1 ")
        .unwrap_err()
        .starts_with("handoff_control_chars"));
}

#[test]
fn until_shape_and_past_rules() {
    let with_until = |until: &str| {
        let mut i = item("t");
        i.until = Some(until.into());
        i
    };
    for bad in [
        "2026/12/20",
        "2026-12-20 ",
        " 2026-12-20",
        "2026-12-2",
        "2026-13-01",
        "2026-02-30",
        "20261220",
        "2026-12-20T09:00",
        "12/20/2026",
    ] {
        let message = validate_items(false, &[with_until(bad)]);
        if bad == "20261220" {
            // Digits alone with no separator are free text, not a date.
            message.unwrap();
        } else {
            assert!(
                message
                    .unwrap_err()
                    .starts_with("handoff_until_invalid: item 0"),
                "{bad:?}"
            );
        }
    }
    for fine in ["2026-12-20", "after the audit", "next week", "v2026"] {
        validate_items(false, &[with_until(fine)]).unwrap();
    }
    // Past: the whole of 2026-12-08 ended before NOW (2026-12-09T00:00Z) in every zone within
    // a day of UTC; 2026-12-12 has not.
    assert!(validate_until_not_past(&[with_until("2026-12-01")], NOW)
        .unwrap_err()
        .starts_with("handoff_until_past: item 0"));
    validate_until_not_past(&[with_until("2026-12-12")], NOW).unwrap();
    validate_until_not_past(&[with_until("whenever")], NOW).unwrap();
    // The index in the refusal is the offending item's.
    assert!(
        validate_until_not_past(&[item("a"), with_until("2026-12-01")], NOW)
            .unwrap_err()
            .starts_with("handoff_until_past: item 1")
    );
}

#[test]
fn the_probe_and_until_of_a_sleep_item_survive_into_the_fold() {
    let mut kept = item("watch");
    kept.status = Some("handed_over".into());
    kept.probe = Some("cort status".into());
    kept.until = Some("2099-01-01".into());
    let mut event = with_role_session(
        ev("aaaa000000000002", EventKind::Sleep, 200),
        "integrator",
        "s1",
    );
    event.items = Some(vec![kept]);
    let folded = fold(vec![event], NOW);
    assert_eq!(folded.items[0].probe.as_deref(), Some("cort status"));
    assert_eq!(folded.items[0].until.as_deref(), Some("2099-01-01"));
    assert_eq!(folded.items[0].state, ItemState::Open);
}
