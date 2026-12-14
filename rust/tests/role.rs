//! Pure-core tests for `cort::role`: the event model, the fold (definitions, placements,
//! leases, drift) and role resolution. No network, no disk; every instant is a chosen ns.

use cort::role::{
    self, fold, resolve_account, resolve_role, Cast, LeaseState, Proposal, Resolution, RoleEvent,
    RoleEventKind,
};

const MIN: i128 = 60_000_000_000;
const NOW: i128 = 1_700_000_000_000_000_000;

fn base(id: &str, kind: RoleEventKind, at: i128) -> RoleEvent {
    RoleEvent {
        id: id.to_string(),
        kind,
        role: None,
        duties: None,
        keeps: None,
        may: None,
        must_not: None,
        answers_to: None,
        if_coordinator_absent: None,
        deputy: None,
        model: None,
        account: None,
        host_kind: None,
        stale_after: None,
        priority: None,
        quote: None,
        host: None,
        session: None,
        why: None,
        by: None,
        as_human: None,
        recorded_at: at.to_string(),
        recorded_machine: None,
        recorded_machine_source: None,
        harness: None,
    }
}

fn define(id: &str, at: i128, name: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Define, at);
    event.role = Some(name.to_string());
    event
}

fn assign(id: &str, at: i128, name: &str, host: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Assign, at);
    event.role = Some(name.to_string());
    event.host = Some(host.to_string());
    event
}

fn unassign(id: &str, at: i128, name: &str, host: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Unassign, at);
    event.role = Some(name.to_string());
    event.host = Some(host.to_string());
    event
}

fn claim(id: &str, at: i128, name: &str, session: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Claim, at);
    event.role = Some(name.to_string());
    event.session = Some(session.to_string());
    event.host = Some("nuc".to_string());
    event
}

fn renew(id: &str, at: i128, name: &str, session: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Renew, at);
    event.role = Some(name.to_string());
    event.session = Some(session.to_string());
    event
}

fn release(id: &str, at: i128, name: &str, session: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Release, at);
    event.role = Some(name.to_string());
    event.session = Some(session.to_string());
    event
}

#[test]
fn define_latest_wins_wholesale() {
    let mut first = define("a000000000000001", 1, "coordinator");
    first.duties = Some("run the fleet".into());
    first.stale_after = Some(10);
    first.deputy = Some(true);
    // A second define that names nothing but the model: duties, stale_after and deputy are
    // absent, not inherited.
    let mut second = define("a000000000000002", 2, "coordinator");
    second.model = Some("glm-5.3".into());
    let cast = fold(vec![second.clone(), first], NOW);
    let definition = &cast.definitions["coordinator"];
    assert_eq!(definition.duties, None);
    assert_eq!(definition.stale_after, role::DEFAULT_STALE_AFTER_MINUTES);
    assert!(!definition.deputy);
    assert_eq!(definition.model.as_deref(), Some("glm-5.3"));
    assert_eq!(definition.definition_id, "a000000000000002");
    // A same-instant tie breaks by id: the later id is the later define.
    let tie = fold(
        vec![second, define("b000000000000001", 2, "coordinator")],
        NOW,
    );
    assert_eq!(
        tie.definitions["coordinator"].definition_id,
        "b000000000000001"
    );
    assert_eq!(cast.definitions.len(), 1);
}

#[test]
fn placements_add_and_remove() {
    let events = vec![
        assign("a000000000000001", 1, "dev", "nuc"),
        assign("a000000000000002", 2, "dev", "think"),
        // A pair whose latest event is an unassign is gone.
        unassign("a000000000000003", 3, "dev", "think"),
        assign("a000000000000004", 4, "ops", "nuc"),
        assign("a000000000000005", 5, "ops", "think"),
        unassign("a000000000000006", 6, "ops", "think"),
        // A later assign undoes the unassign; an unassign of a host never assigned is inert.
        assign("a000000000000007", 7, "ops", "think"),
        unassign("a000000000000008", 8, "ops", "mac"),
    ];
    let cast = fold(events, NOW);
    let pairs: Vec<&cort::role::Placement> = cast.placements.iter().collect();
    assert_eq!(pairs.len(), 3, "{pairs:?}");
    assert!(cast.placements.contains(&cort::role::Placement {
        role: "dev".into(),
        host: "nuc".into()
    }));
    assert!(!cast.placements.contains(&cort::role::Placement {
        role: "dev".into(),
        host: "think".into()
    }));
    assert!(cast.placements.contains(&cort::role::Placement {
        role: "ops".into(),
        host: "nuc".into()
    }));
    assert!(cast.placements.contains(&cort::role::Placement {
        role: "ops".into(),
        host: "think".into()
    }));
    assert!(!cast.placements.contains(&cort::role::Placement {
        role: "ops".into(),
        host: "mac".into()
    }));
}

#[test]
fn lease_is_live_then_stale_at_stale_after() {
    let claimed_at = NOW - 30 * MIN;
    let events = vec![claim("a000000000000001", claimed_at, "dev", "s1")];
    // Unsorted input proves the fold orders by recorded_at itself.
    let cast = fold(events.clone(), claimed_at + 30 * MIN - 1);
    assert_eq!(cast.leases["dev"].state, LeaseState::Live);
    let cast = fold(events, claimed_at + 30 * MIN);
    assert_eq!(cast.leases["dev"].state, LeaseState::Stale);
    // The role's own --stale-after overrides the default.
    let mut short = define("a000000000000002", 0, "dev");
    short.stale_after = Some(5);
    let events = vec![short, claim("a000000000000001", NOW - 5 * MIN, "dev", "s1")];
    assert_eq!(
        fold(events.clone(), NOW - 1).leases["dev"].state,
        LeaseState::Live
    );
    assert_eq!(fold(events, NOW).leases["dev"].state, LeaseState::Stale);
    // A re-define without --stale-after resets the lease window to the default.
    let events = vec![
        claim("a000000000000001", NOW - 10 * MIN, "dev", "s1"),
        define("a000000000000003", NOW - 9 * MIN, "dev"),
    ];
    assert_eq!(fold(events, NOW).leases["dev"].state, LeaseState::Live);
}

#[test]
fn release_ends_the_lease_and_reclaim_starts_a_new_one() {
    let events = vec![
        claim("a000000000000001", NOW - 30 * MIN, "dev", "s1"),
        release("a000000000000002", NOW - 20 * MIN, "dev", "s1"),
    ];
    let cast = fold(events.clone(), NOW);
    let lease = &cast.leases["dev"];
    assert_eq!(lease.state, LeaseState::Released);
    assert!(!lease.ended_with_sleep);
    assert_eq!(lease.session, "s1");
    // A sleep release is the one that ends with sleep (w2 writes those).
    let sleep = {
        let mut event = release("a000000000000003", NOW - 10 * MIN, "dev", "s2");
        event.why = Some("sleep".into());
        event
    };
    let events = vec![
        claim("a000000000000004", NOW - 60 * MIN, "dev", "s2"),
        sleep,
    ];
    assert!(fold(events, NOW).leases["dev"].ended_with_sleep);
    // A release by the coordinator targets the holder's session and ends only that tenure.
    let mut forced = release("a000000000000005", NOW - 5 * MIN, "dev", "s3");
    forced.by = Some("coord".into());
    let events = vec![
        claim("a000000000000006", NOW - 25 * MIN, "dev", "s3"),
        forced,
        claim("a000000000000007", NOW - 4 * MIN, "dev", "s4"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s4");
    assert_eq!(lease.state, LeaseState::Live);
}

#[test]
fn takeover_of_a_stale_lease() {
    let events = vec![
        claim("a000000000000001", NOW - 60 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - MIN, "dev", "s2"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.claimed_at, (NOW - MIN).to_string());
}

#[test]
fn concurrent_claims_the_earliest_live_claim_wins() {
    let events = vec![
        claim("a000000000000001", NOW - 10 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 9 * MIN, "dev", "s2"),
    ];
    let lease = &fold(events.clone(), NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    // A renew cannot buy priority: with both sessions live, the earliest claim still wins and
    // the holder's last_seen stays its own newest claim or renew.
    let events = vec![
        claim("a000000000000001", NOW - 10 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 9 * MIN, "dev", "s2"),
        renew("a000000000000003", NOW - MIN, "dev", "s2"),
    ];
    let lease = &fold(events.clone(), NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.last_seen, (NOW - 10 * MIN).to_string());
    // The loser's own release drops it; the earliest claim keeps the lease.
    let events = vec![
        claim("a000000000000001", NOW - 10 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 9 * MIN, "dev", "s2"),
        renew("a000000000000003", NOW - MIN, "dev", "s2"),
        release("a000000000000004", NOW - 30_000_000_000, "dev", "s2"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.state, LeaseState::Live);
}

#[test]
fn renew_refreshes_last_seen_and_keeps_the_lease_live() {
    // Forty minutes old is past the default window: without a renew the lease is stale.
    let events = vec![claim("a000000000000001", NOW - 40 * MIN, "dev", "s1")];
    assert_eq!(fold(events, NOW).leases["dev"].state, LeaseState::Stale);
    let events = vec![
        claim("a000000000000001", NOW - 40 * MIN, "dev", "s1"),
        renew("a000000000000002", NOW - 2 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.claimed_at, (NOW - 40 * MIN).to_string());
    assert_eq!(lease.last_seen, (NOW - 2 * MIN).to_string());
}

#[test]
fn drift_only_on_fields_the_profile_names() {
    let mut profile = define("a000000000000001", 1, "dev");
    profile.model = Some("glm-5.3".into());
    let mut off_model = claim("a000000000000002", NOW - MIN, "dev", "s1");
    off_model.model = Some("sonnet-9".into());
    off_model.account = Some("someone-else".into());
    let lease = &fold(vec![profile.clone(), off_model.clone()], NOW).leases["dev"];
    // The profile names no account, so a different account is not drift.
    assert_eq!(lease.drift, vec!["model".to_string()]);

    let mut both = define("a000000000000003", 2, "dev");
    both.model = Some("glm-5.3".into());
    both.account = Some("yanggf".into());
    let lease = &fold(vec![both.clone(), off_model.clone()], NOW).leases["dev"];
    assert_eq!(
        lease.drift,
        vec!["model".to_string(), "account".to_string()]
    );

    // A lease without a model is unknown, not drifted.
    let mut bare = claim("a000000000000004", NOW - MIN, "dev", "s2");
    bare.account = Some("yanggf".into());
    let lease = &fold(vec![both, bare], NOW).leases["dev"];
    assert!(lease.drift.is_empty());

    // No profile at all, and no drift on a stale lease either.
    assert!(fold(vec![off_model.clone()], NOW).leases["dev"]
        .drift
        .is_empty());
    let old = {
        let mut event = off_model;
        event.recorded_at = (NOW - 60 * MIN).to_string();
        event
    };
    assert!(fold(vec![profile, old], NOW).leases["dev"].drift.is_empty());
}

#[test]
fn unknown_kinds_are_read_leniently_and_change_nothing() {
    let body = r#"{"id":"a000000000000001","kind":"pause","role":"dev","session":"s1","recorded_at":"7","note":"written by a newer cort"}"#;
    let event = role::parse_event(body).unwrap();
    assert_eq!(event.kind, RoleEventKind::Unknown);
    assert_eq!(event.role.as_deref(), Some("dev"));
    assert_eq!(event.recorded_at, "7");
    let cast = fold(vec![event], NOW);
    assert!(cast.definitions.is_empty() && cast.placements.is_empty() && cast.leases.is_empty());
    // A known kind whose fields do not parse is an error, and so is a body that is not JSON.
    assert!(role::parse_event(
        r#"{"id":"x","kind":"define","stale_after":"soon","recorded_at":"1"}"#
    )
    .is_err());
    assert!(role::parse_event(r#"{"id":"x","kind":"claim"}"#).is_err());
    assert!(role::parse_event("not json").is_err());
    // A stored event round-trips through its own serialization.
    let mut event = define("a000000000000002", 3, "coordinator");
    event.deputy = Some(true);
    event.stale_after = Some(12);
    let back = role::parse_event(&serde_json::to_string(&event).unwrap()).unwrap();
    assert_eq!(back, event);
}

#[test]
fn role_names_must_fit_the_shape() {
    for good in ["c", "coordinator", "dev-2", "0ops", &"x".repeat(40)] {
        assert!(role::valid_role_name(good), "{good}");
        assert!(role::check_role_name(good).is_ok(), "{good}");
    }
    for bad in [
        "",
        "-lead",
        "Upper",
        "under_score",
        "spaced name",
        "中文",
        &"x".repeat(41),
        "dot.name",
    ] {
        assert!(!role::valid_role_name(bad), "{bad}");
        let error = role::check_role_name(bad).unwrap_err();
        assert!(error.starts_with("role_name_invalid"), "{error}");
    }
}

#[test]
fn held_by_lists_the_session_leases_that_stand() {
    let events = vec![
        claim("a000000000000001", NOW - MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 2 * MIN, "ops", "s1"),
        claim("a000000000000003", NOW - 3 * MIN, "web", "s2"),
        release("a000000000000004", NOW - MIN, "web", "s2"),
    ];
    let cast: Cast = fold(events, NOW);
    let held: Vec<&str> = cast.held_by("s1").iter().map(|l| l.role.as_str()).collect();
    assert_eq!(held, ["dev", "ops"]);
    assert!(cast.held_by("s2").is_empty());
}

#[test]
fn define_priority_defaults_to_100_and_replaces_wholesale() {
    let mut low = define("a000000000000001", 1, "dev");
    low.priority = Some(5);
    let cast = fold(vec![low.clone()], NOW);
    assert_eq!(cast.definitions["dev"].priority, 5);
    assert_eq!(role::DEFAULT_PRIORITY, 100);
    // Absent means the default, and a re-define without --priority resets it wholesale.
    let cast = fold(vec![low, define("a000000000000002", 2, "dev")], NOW);
    assert_eq!(cast.definitions["dev"].priority, role::DEFAULT_PRIORITY);
    // The first-define time is the earliest define ever recorded, not the winning one's.
    assert_eq!(cast.first_defined_at["dev"], "1");
}

#[test]
fn a_held_role_beats_a_free_assigned_one() {
    // The session holds web live while dev sits free on this host: the held role wins, because a
    // resume or a compaction must keep its role rather than migrate to a free placement.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "dev", "nuc"),
            claim("a000000000000002", NOW - MIN, "web", "s9"),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Held { role: "web".into() }
    );
}

#[test]
fn assigned_roles_order_by_priority_then_first_define_then_name() {
    fn prio(id: &str, at: i128, name: &str, priority: u32) -> RoleEvent {
        let mut event = define(id, at, name);
        event.priority = Some(priority);
        event
    }
    // Priority beats name: zz wins though its name sorts last and it was defined last.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "dev", "nuc"),
            assign("a000000000000002", 2, "zz", "nuc"),
            define("a000000000000003", 3, "dev"),
            prio("a000000000000004", 4, "zz", 1),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "zz".into() }
    );
    // A priority tie breaks by the role's FIRST define time, not the winning define's: mm was
    // first defined at 10, bb at 20, and bb's re-define at 30 does not move it ahead of mm.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "mm", "nuc"),
            assign("a000000000000002", 2, "bb", "nuc"),
            define("a000000000000003", 10, "mm"),
            define("a000000000000004", 20, "bb"),
            define("a000000000000005", 30, "bb"),
        ],
        NOW,
    );
    assert_eq!(cast.definitions["bb"].definition_id, "a000000000000005");
    assert_eq!(cast.first_defined_at["bb"], "20");
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "mm".into() }
    );
    // But the priority itself comes from the winning define: bb re-defined with priority 1
    // beats mm's earlier first define.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "mm", "nuc"),
            assign("a000000000000002", 2, "bb", "nuc"),
            define("a000000000000003", 10, "mm"),
            define("a000000000000004", 20, "bb"),
            prio("a000000000000005", 30, "bb", 1),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "bb".into() }
    );
    // Name breaks a tie of priority and first-define instant.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "nn", "nuc"),
            assign("a000000000000002", 2, "mm", "nuc"),
            define("a000000000000003", 10, "nn"),
            define("a000000000000004", 10, "mm"),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "mm".into() }
    );
    // A placement with no definition sorts after every defined one, whatever its name.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "aa", "nuc"),
            assign("a000000000000002", 2, "zz", "nuc"),
            prio("a000000000000003", 10, "zz", 9),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "zz".into() }
    );
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "bb", "nuc"),
            assign("a000000000000002", 2, "aa", "nuc"),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "aa".into() }
    );
}

#[test]
fn resolve_role_follows_the_wake_order() {
    fn cast_with(events: Vec<RoleEvent>) -> Cast {
        fold(events, NOW)
    }
    // Explicit beats everything, including a role this session holds.
    let cast = cast_with(vec![claim("a000000000000001", NOW - MIN, "dev", "s1")]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s1", Some("ops")),
        Resolution::Explicit { role: "ops".into() }
    );
    // A role assigned to this host with a free lease resolves as assigned.
    let cast = cast_with(vec![
        assign("a000000000000001", 1, "ops", "nuc"),
        assign("a000000000000002", 2, "dev", "nuc"),
    ]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "dev".into() }
    );
    // A stale assigned lease is still resolvable (a takeover waiting to happen); a live lease
    // held by another session is not, and the session's own live role wins over every free
    // placement.
    let cast = cast_with(vec![
        assign("a000000000000001", 1, "ops", "nuc"),
        assign("a000000000000002", 2, "dev", "nuc"),
        claim("a000000000000003", NOW - 60 * MIN, "ops", "someone"),
        claim("a000000000000004", NOW - MIN, "dev", "elsewhere"),
        claim("a000000000000005", NOW - MIN, "web", "s9"),
    ]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Held { role: "web".into() }
    );
    // Without a role of its own, the stale assigned one is the takeover waiting to happen.
    let cast = cast_with(vec![
        assign("a000000000000001", 1, "ops", "nuc"),
        assign("a000000000000002", 2, "dev", "nuc"),
        claim("a000000000000003", NOW - 60 * MIN, "ops", "someone"),
        claim("a000000000000004", NOW - MIN, "dev", "elsewhere"),
    ]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "ops".into() }
    );
    let cast = cast_with(vec![
        assign("a000000000000001", 1, "dev", "nuc"),
        claim("a000000000000002", NOW - MIN, "dev", "elsewhere"),
        claim("a000000000000003", NOW - MIN, "web", "s9"),
    ]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Held { role: "web".into() }
    );
    // Nothing resolves: the answer names this host's assigned roles and their holders.
    let cast = cast_with(vec![
        assign("a000000000000001", 1, "ops", "nuc"),
        assign("a000000000000002", 2, "dev", "mac"),
        claim("a000000000000003", NOW - MIN, "ops", "elsewhere"),
        claim("a000000000000004", NOW - MIN, "dev", "elsewhere"),
    ]);
    match resolve_role(&cast, "nuc", "s9", None) {
        Resolution::Unknown { assigned, holders } => {
            assert_eq!(assigned, ["ops"]);
            assert_eq!(holders.len(), 1);
            assert_eq!(holders[0].session, "elsewhere");
            assert_eq!(holders[0].state, LeaseState::Live);
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
    // Roles on other hosts never resolve for this one.
    let cast = cast_with(vec![assign("a000000000000001", 1, "dev", "mac")]);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Unknown {
            assigned: Vec::new(),
            holders: Vec::new(),
        }
    );
}

#[test]
fn account_resolution_follows_the_documented_order() {
    assert_eq!(
        resolve_account(Some(" explicit "), Some("env"), Some("/home/x/.claude")),
        "explicit"
    );
    assert_eq!(
        resolve_account(None, Some(" env-account "), Some("/home/x/.claude")),
        "env-account"
    );
    assert_eq!(
        resolve_account(None, Some("  "), Some("/home/me/.config/claude-here")),
        "claude-here"
    );
    assert_eq!(resolve_account(None, None, Some("/")), "default");
    assert_eq!(resolve_account(None, None, None), "default");
    // A basename this build cannot use is skipped, not recorded.
    assert_eq!(
        resolve_account(None, None, Some("/home/me/\u{7}bad")),
        "default"
    );
}

#[test]
fn a_takeover_ends_the_previous_tenure_so_it_cannot_come_back() {
    // s1 went idle, s2 took over, then s2 released: nobody holds the role. The old per-session
    // fold handed it back to s1 (its claim was never ended).
    let events = vec![
        claim("a000000000000001", NOW - 60 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 20 * MIN, "dev", "s2"),
        release("a000000000000003", NOW - 10 * MIN, "dev", "s2"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Released);
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.claimed_at, (NOW - 20 * MIN).to_string());
}

#[test]
fn the_old_holders_renew_after_a_takeover_is_ignored() {
    // Well after the takeover.
    let events = vec![
        claim("a000000000000001", NOW - 60 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 20 * MIN, "dev", "s2"),
        renew("a000000000000003", NOW - 10 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.last_seen, (NOW - 20 * MIN).to_string());
    // Recorded one nanosecond after the takeover claim, the race the integrator named.
    let events = vec![
        claim("a000000000000001", NOW - 60 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 20 * MIN, "dev", "s2"),
        renew("a000000000000003", NOW - 20 * MIN + 1, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.last_seen, (NOW - 20 * MIN).to_string());
    // The same renew arriving before the claim is the holder's own, and it keeps the lease live
    // at the claim: s2's claim is then the rejected one.
    let events = vec![
        claim("a000000000000001", NOW - 40 * MIN, "dev", "s1"),
        renew("a000000000000003", NOW - 20 * MIN - 1, "dev", "s1"),
        claim("a000000000000002", NOW - 20 * MIN, "dev", "s2"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.state, LeaseState::Live);
}

#[test]
fn release_then_reclaim_by_the_same_or_another_session() {
    let events = vec![
        claim("a000000000000001", NOW - 50 * MIN, "dev", "s1"),
        release("a000000000000002", NOW - 40 * MIN, "dev", "s1"),
        claim("a000000000000003", NOW - 30 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.claimed_at, (NOW - 30 * MIN).to_string());
    assert_eq!(lease.state, LeaseState::Stale);
    // A different session claims straight after the release, while s1 would still be live.
    let events = vec![
        claim("a000000000000001", NOW - 5 * MIN, "dev", "s1"),
        release("a000000000000002", NOW - 4 * MIN, "dev", "s1"),
        claim("a000000000000003", NOW - 3 * MIN, "dev", "s2"),
        release("a000000000000004", NOW - 2 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    // s1's second release is not the holder's: ignored.
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.state, LeaseState::Live);
}

#[test]
fn a_same_nanosecond_tie_is_broken_by_id_whatever_the_input_order() {
    let a = claim("a000000000000001", NOW - MIN, "dev", "sa");
    let b = claim("b000000000000001", NOW - MIN, "dev", "sb");
    for events in [vec![a.clone(), b.clone()], vec![b, a]] {
        let lease = &fold(events, NOW).leases["dev"];
        assert_eq!(lease.session, "sa");
    }
}

#[test]
fn stale_after_and_priority_are_bounded() {
    let args = |stale_after, priority| role::DefineArgs {
        role: "dev".into(),
        stale_after,
        priority,
        ..Default::default()
    };
    for ok in [1, 30, 1440] {
        assert!(role::validate_define(&args(Some(ok), None)).is_ok(), "{ok}");
    }
    for bad in [0, 1441, u32::MAX] {
        let error = role::validate_define(&args(Some(bad), None)).unwrap_err();
        assert!(error.starts_with("role_stale_after_invalid"), "{error}");
    }
    for ok in [0, 100, 1_000_000] {
        assert!(role::validate_define(&args(None, Some(ok))).is_ok(), "{ok}");
    }
    let error = role::validate_define(&args(None, Some(1_000_001))).unwrap_err();
    assert!(error.starts_with("role_priority_invalid"), "{error}");
}

#[test]
fn an_undefined_role_sorts_after_a_defined_one_of_any_priority() {
    // `zzz` is defined with the largest priority and an unreadable instant; `aaa` has no card.
    // A sentinel (u32::MAX / i128::MAX) would tie them and let the name pick `aaa`.
    let mut worst = define("a000000000000001", 1, "zzz");
    worst.priority = Some(u32::MAX);
    worst.recorded_at = "not-a-number".into();
    let cast = fold(
        vec![
            worst,
            assign("a000000000000002", 2, "aaa", "nuc"),
            assign("a000000000000003", 3, "zzz", "nuc"),
        ],
        NOW,
    );
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "zzz".into() }
    );
}

#[test]
fn a_held_but_stale_role_is_not_resolved_as_held() {
    // s9's own web lease went stale; the free assigned dev wins instead of Held.
    let cast = fold(
        vec![
            assign("a000000000000001", 1, "dev", "nuc"),
            claim("a000000000000002", NOW - 60 * MIN, "web", "s9"),
        ],
        NOW,
    );
    assert_eq!(cast.leases["web"].state, LeaseState::Stale);
    assert_eq!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Assigned { role: "dev".into() }
    );
    let cast = fold(
        vec![claim("a000000000000002", NOW - 60 * MIN, "web", "s9")],
        NOW,
    );
    assert!(matches!(
        resolve_role(&cast, "nuc", "s9", None),
        Resolution::Unknown { .. }
    ));
}

#[test]
fn the_fold_orders_a_shuffled_multi_event_history_by_recorded_at() {
    // Written release s1, claim s2, renew s2 in this order of arrival, recorded the other way
    // round: the fold must replay by (recorded_at, id), never by input position.
    let events = vec![
        renew("a000000000000001", NOW - 10 * MIN, "dev", "s2"),
        claim("a000000000000002", NOW - 30 * MIN, "dev", "s2"),
        release("a000000000000003", NOW - 40 * MIN, "dev", "s1"),
        claim("a000000000000004", NOW - 50 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.claimed_at, (NOW - 30 * MIN).to_string());
    assert_eq!(lease.last_seen, (NOW - 10 * MIN).to_string());
}

#[test]
fn a_self_reclaim_while_holding_is_not_a_takeover_and_restarts_claimed_at() {
    let events = vec![
        claim("a000000000000001", NOW - 20 * MIN, "dev", "s1"),
        claim("a000000000000002", NOW - 5 * MIN, "dev", "s1"),
    ];
    let lease = &fold(events.clone(), NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.claimed_at, (NOW - 5 * MIN).to_string());
    assert_eq!(lease.last_seen, (NOW - 5 * MIN).to_string());
    // The tenure restarted (the fold keeps no separate `taken_over` mark for it: that mark is only
    // visible through the ended tenure, which a later release overwrites; the store test
    // `a_self_reclaim_reports_no_takeover` covers the reported side). Releasing ends the new one.
    let mut events = events;
    events.push(release("a000000000000003", NOW - MIN, "dev", "s1"));
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Released);
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.claimed_at, (NOW - 5 * MIN).to_string());
    assert!(!lease.ended_with_sleep);
}

#[test]
fn renew_and_release_with_no_holder_change_nothing() {
    let cast = fold(
        vec![
            renew("a000000000000001", NOW - 5 * MIN, "dev", "s1"),
            release("a000000000000002", NOW - 4 * MIN, "dev", "s1"),
        ],
        NOW,
    );
    assert!(cast.leases.is_empty(), "{:?}", cast.leases);
    // After the holder released, its late renew does not revive it and another's release is
    // ignored: the ended tenure keeps its own last_seen.
    let events = vec![
        claim("a000000000000001", NOW - 20 * MIN, "dev", "s1"),
        release("a000000000000002", NOW - 10 * MIN, "dev", "s1"),
        renew("a000000000000003", NOW - 5 * MIN, "dev", "s1"),
        release("a000000000000004", NOW - 4 * MIN, "dev", "s2"),
    ];
    let lease = &fold(events, NOW).leases["dev"];
    assert_eq!(lease.session, "s1");
    assert_eq!(lease.state, LeaseState::Released);
    assert_eq!(lease.last_seen, (NOW - 20 * MIN).to_string());
    // A foreign release of a live tenure changes nothing: s1 still holds.
    let live = fold(
        vec![
            claim("a000000000000001", NOW - 5 * MIN, "dev", "s1"),
            release("a000000000000002", NOW - 4 * MIN, "dev", "s2"),
        ],
        NOW,
    );
    assert_eq!(live.leases["dev"].session, "s1");
    assert_eq!(live.leases["dev"].state, LeaseState::Live);
}

#[test]
fn a_takeover_happens_at_exactly_stale_after_and_not_one_nanosecond_before() {
    // The default stale_after is 30 minutes; the holder is live while t - last_seen < 30 min.
    let held = claim("a000000000000001", NOW - 40 * MIN, "dev", "s1");
    let at = NOW - 40 * MIN + 30 * MIN;
    let taken = fold(
        vec![held.clone(), claim("a000000000000002", at, "dev", "s2")],
        NOW,
    );
    assert_eq!(taken.leases["dev"].session, "s2");
    let early = fold(
        vec![held, claim("a000000000000002", at - 1, "dev", "s2")],
        NOW,
    );
    assert_eq!(early.leases["dev"].session, "s1");
}

#[test]
fn a_host_name_past_64_characters_is_a_valid_placement_host() {
    // A GitHub macOS runner's hostname exceeded 64 characters (CI run 48281615654).
    assert!(cort::role::validate_host(&"m".repeat(100)).is_ok());
    assert!(cort::role::validate_host(&"m".repeat(253)).is_ok());
    assert!(cort::role::validate_host(&"m".repeat(254)).is_err());
}

fn undefine(id: &str, at: i128, name: &str) -> RoleEvent {
    let mut event = base(id, RoleEventKind::Undefine, at);
    event.role = Some(name.to_string());
    event
}

#[test]
fn an_undefine_body_parses_and_an_unknown_kind_still_reads_as_unknown() {
    let body = r#"{"id":"a000000000000009","kind":"undefine","role":"dev","session":"s1","recorded_at":"7"}"#;
    let event = role::parse_event(body).unwrap();
    assert_eq!(event.kind, RoleEventKind::Undefine);
    assert_eq!(role::kind_name(RoleEventKind::Undefine), "undefine");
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

#[test]
fn define_undefine_define_folds_to_the_second_card_with_a_fresh_first_defined_at() {
    let mut second = define("a000000000000003", 30, "dev");
    second.duties = Some("second card".into());
    let mut first = define("a000000000000001", 10, "dev");
    first.duties = Some("first card".into());
    // Shuffled input: the fold orders by (recorded_at, id) over define and undefine alike.
    let cast = fold(
        vec![
            second.clone(),
            undefine("a000000000000002", 20, "dev"),
            first,
        ],
        NOW,
    );
    assert_eq!(
        cast.definitions["dev"].duties.as_deref(),
        Some("second card")
    );
    assert_eq!(cast.first_defined_at["dev"], "30");
    // Without the later define the card is gone, and so is its first-define instant.
    let gone = fold(
        vec![
            define("a000000000000001", 10, "dev"),
            undefine("a000000000000002", 20, "dev"),
        ],
        NOW,
    );
    assert!(gone.definitions.is_empty() && gone.first_defined_at.is_empty());
    // An undefine of a role never defined changes nothing.
    let none = fold(vec![undefine("a000000000000002", 20, "dev")], NOW);
    assert!(none.definitions.is_empty());
}

// #19 t1: the proposal (pure, §2/§13.5) and the fold guards (§13.1/§13.2). `ap` marks an
// event as written by an agent-run accept line.

fn ap(mut event: RoleEvent) -> RoleEvent {
    event.as_human = Some(role::AGENT_PROPOSAL.to_string());
    event
}

fn prio_define(id: &str, at: i128, name: &str, priority: u32) -> RoleEvent {
    let mut event = define(id, at, name);
    event.priority = Some(priority);
    event
}

fn assign_by(id: &str, at: i128, name: &str, host: &str, session: &str) -> RoleEvent {
    let mut event = assign(id, at, name, host);
    event.session = Some(session.to_string());
    event
}

#[test]
fn proposal_with_nothing_defined_is_the_coordinator_unless_it_is_blocked() {
    // §2's first row: no card stands, so the proposal is `coordinator`.
    assert_eq!(
        role::propose(&fold(vec![], NOW), "nuc"),
        Proposal::Coordinator
    );
    // Blocked by a placement on another host (§13.5 names the blocker in the brief).
    let placed = fold(
        vec![assign("a000000000000001", 1, "coordinator", "think")],
        NOW,
    );
    assert_eq!(role::propose(&placed, "nuc"), Proposal::Blocked);
    // Blocked by an unreleased lease, live or stale: a stale holder is never taken over.
    for age in [MIN, 60 * MIN] {
        let held = fold(
            vec![claim("a000000000000001", NOW - age, "coordinator", "other")],
            NOW,
        );
        assert_eq!(role::propose(&held, "nuc"), Proposal::Blocked, "age {age}");
    }
    // A released lease blocks nothing.
    let released = fold(
        vec![
            claim("a000000000000001", NOW - 60 * MIN, "coordinator", "other"),
            release("a000000000000002", NOW - 40 * MIN, "coordinator", "other"),
        ],
        NOW,
    );
    assert_eq!(role::propose(&released, "nuc"), Proposal::Coordinator);
}

#[test]
fn proposal_picks_the_unblocked_role_by_priority_then_first_define_then_name() {
    let base = vec![
        prio_define("a000000000000001", NOW - 90 * MIN, "dev", 50),
        prio_define("a000000000000002", NOW - 80 * MIN, "ops", 10),
        prio_define("a000000000000003", NOW - 70 * MIN, "web", 10),
        prio_define("a000000000000004", NOW - 70 * MIN, "aaa", 10),
    ];
    // Lowest priority first; the prio-10 tie breaks by first-define time (`ops` before the
    // `web`/`aaa` pair), then by name (`aaa` before `web` at the same instant).
    assert_eq!(
        role::propose(&fold(base.clone(), NOW), "nuc"),
        Proposal::Role("ops".into())
    );
    let mut events = base.clone();
    events.push(claim("b000000000000001", NOW - MIN, "ops", "other"));
    assert_eq!(
        role::propose(&fold(events.clone(), NOW), "nuc"),
        Proposal::Role("aaa".into()),
        "a live lease blocks `ops`"
    );
    events.push(assign("b000000000000002", NOW - MIN, "aaa", "think"));
    assert_eq!(
        role::propose(&fold(events.clone(), NOW), "nuc"),
        Proposal::Role("web".into()),
        "a placement on another host blocks `aaa`"
    );
    events.push(claim("b000000000000003", NOW - 60 * MIN, "web", "other"));
    events.push(assign("b000000000000004", NOW - MIN, "dev", "think"));
    assert_eq!(
        role::propose(&fold(events, NOW), "nuc"),
        Proposal::Blocked,
        "a stale lease blocks `web` and the foreign placement blocks `dev`: nothing is proposed"
    );
}

#[test]
fn proposal_is_held_when_a_role_here_is_held_by_another_session() {
    // §2's fourth row: a placement on this host with a live holder elsewhere.
    let cast = fold(
        vec![
            define("a000000000000001", NOW - 90 * MIN, "dev"),
            assign("a000000000000002", NOW - 80 * MIN, "dev", "nuc"),
            claim("a000000000000003", NOW - MIN, "dev", "other"),
        ],
        NOW,
    );
    assert_eq!(role::propose(&cast, "nuc"), Proposal::Held);
}

#[test]
fn an_agent_proposal_define_is_ignored_over_a_standing_card() {
    let mut human = define("a000000000000001", NOW - 90 * MIN, "dev");
    human.duties = Some("the human card".into());
    let mut agent = ap(define("a000000000000002", NOW - 80 * MIN, "dev"));
    agent.duties = Some("the agent card".into());
    // The race the guard exists for: the human's card stands, untouched and unmarked.
    let cast = fold(vec![agent.clone(), human.clone()], NOW);
    assert_eq!(
        cast.definitions["dev"].duties.as_deref(),
        Some("the human card")
    );
    assert_eq!(cast.definitions["dev"].definition_id, human.id);
    assert!(
        !cast.proposed_definitions.contains("dev"),
        "an ignored proposal leaves no provenance"
    );
    // A second agent define over the first agent card is ignored the same way.
    let mut agent2 = ap(define("a000000000000003", NOW - 70 * MIN, "dev"));
    agent2.duties = Some("the later agent card".into());
    let cast = fold(vec![agent, agent2], NOW);
    assert_eq!(
        cast.definitions["dev"].duties.as_deref(),
        Some("the agent card")
    );
    assert!(cast.proposed_definitions.contains("dev"));
    // Vice versa: a later human define replaces the agent's card and clears provenance (§13.1).
    let cast = fold(
        vec![ap(define("a000000000000001", NOW - 90 * MIN, "dev")), human],
        NOW,
    );
    assert_eq!(
        cast.definitions["dev"].duties.as_deref(),
        Some("the human card")
    );
    assert!(!cast.proposed_definitions.contains("dev"));
    // An undefine clears the card and its provenance alike.
    let cast = fold(
        vec![
            ap(define("a000000000000001", NOW - 90 * MIN, "dev")),
            undefine("a000000000000002", NOW - 80 * MIN, "dev"),
        ],
        NOW,
    );
    assert!(cast.definitions.is_empty() && cast.proposed_definitions.is_empty());
}

#[test]
fn an_agent_proposal_claim_never_takes_an_unreleased_lease() {
    // Skewed clocks: the holder renewed after the agent's (lagging) claim timestamp, so the
    // holder looks stale at the claim's instant and live at `now`. The guard ignores liveness
    // altogether — no holder, or the same session, is the only way an agent claim wins.
    let cast = fold(
        vec![
            claim("a000000000000001", NOW - 90 * MIN, "dev", "a-session"),
            ap(claim(
                "a000000000000002",
                NOW - 50 * MIN,
                "dev",
                "b-session",
            )),
            renew("a000000000000003", NOW - 10 * MIN, "dev", "a-session"),
        ],
        NOW,
    );
    let lease = &cast.leases["dev"];
    assert_eq!(lease.session, "a-session");
    assert_eq!(lease.state, LeaseState::Live);
    // Two agent-proposal claims race: the first stands even after it goes stale, because the
    // second is a proposal and a stale holder is never taken over by one.
    let cast = fold(
        vec![
            ap(claim(
                "a000000000000001",
                NOW - 80 * MIN,
                "dev",
                "a-session",
            )),
            ap(claim(
                "a000000000000002",
                NOW - 40 * MIN,
                "dev",
                "b-session",
            )),
        ],
        NOW,
    );
    let lease = &cast.leases["dev"];
    assert_eq!(lease.session, "a-session");
    assert_eq!(lease.state, LeaseState::Stale);
    // No holder: the agent claim wins. After a release: it wins. Same session: it refreshes.
    let cast = fold(
        vec![ap(claim("a000000000000001", NOW - MIN, "dev", "a-session"))],
        NOW,
    );
    assert_eq!(cast.leases["dev"].session, "a-session");
    let cast = fold(
        vec![
            claim("a000000000000001", NOW - 90 * MIN, "dev", "a-session"),
            release("a000000000000002", NOW - 80 * MIN, "dev", "a-session"),
            ap(claim("a000000000000003", NOW - MIN, "dev", "b-session")),
        ],
        NOW,
    );
    assert_eq!(cast.leases["dev"].session, "b-session");
    let cast = fold(
        vec![
            claim("a000000000000001", NOW - 90 * MIN, "dev", "a-session"),
            ap(claim("a000000000000002", NOW - MIN, "dev", "a-session")),
        ],
        NOW,
    );
    let lease = &cast.leases["dev"];
    assert_eq!(lease.session, "a-session");
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.claimed_at, (NOW - MIN).to_string());
}

#[test]
fn an_agent_proposal_assign_stands_only_for_a_live_lease_without_a_foreign_placement() {
    let card = define("a000000000000001", NOW - 100 * MIN, "dev");
    // No lease at all: ignored, so a losing race leaves no placement to unassign (§13.1).
    let cast = fold(
        vec![
            card.clone(),
            ap(assign_by(
                "a000000000000002",
                NOW - 90 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
        ],
        NOW,
    );
    assert!(cast.placements.is_empty(), "{:?}", cast.placements);
    // A lease that is stale at the assign's instant: ignored.
    let cast = fold(
        vec![
            card.clone(),
            claim("a000000000000002", NOW - 90 * MIN, "dev", "s1"),
            ap(assign_by(
                "a000000000000003",
                NOW - 50 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
        ],
        NOW,
    );
    assert!(cast.placements.is_empty(), "{:?}", cast.placements);
    // Another host was placed first: ignored, and the foreign placement stands alone.
    let cast = fold(
        vec![
            card.clone(),
            claim("a000000000000002", NOW - 20 * MIN, "dev", "s1"),
            assign("a000000000000003", NOW - 15 * MIN, "dev", "think"),
            ap(assign_by(
                "a000000000000004",
                NOW - 10 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
        ],
        NOW,
    );
    assert_eq!(cast.placements.len(), 1);
    assert!(cast.placements.contains(&role::Placement {
        role: "dev".into(),
        host: "think".into()
    }));
    assert!(cast.proposed_placements.is_empty());
    // The accept line's own shape: live lease, no foreign placement — it stands, marked.
    let placed = || {
        vec![
            card.clone(),
            claim("a000000000000002", NOW - 20 * MIN, "dev", "s1"),
            ap(assign_by(
                "a000000000000003",
                NOW - 10 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
        ]
    };
    let cast = fold(placed(), NOW);
    let placement = role::Placement {
        role: "dev".into(),
        host: "nuc".into(),
    };
    assert!(cast.placements.contains(&placement));
    assert!(cast.proposed_placements.contains(&placement));
    // A later assign without the proposal clears the placement's provenance (§13.3).
    let mut events = placed();
    events.push(assign("a000000000000004", NOW - 5 * MIN, "dev", "nuc"));
    let cast = fold(events.clone(), NOW);
    assert!(cast.placements.contains(&placement));
    assert!(cast.proposed_placements.is_empty());
    // And an unassign clears placement and provenance together.
    events.push(unassign("a000000000000005", NOW - 4 * MIN, "dev", "nuc"));
    let cast = fold(events, NOW);
    assert!(cast.placements.is_empty() && cast.proposed_placements.is_empty());
    // A non-proposal assign keeps its old meaning: it stands with no lease at all.
    let cast = fold(
        vec![
            card,
            assign("a000000000000002", NOW - 90 * MIN, "dev", "nuc"),
        ],
        NOW,
    );
    assert!(cast.placements.contains(&placement));
    assert!(cast.proposed_placements.is_empty());
}

fn stale_define(id: &str, at: i128, name: &str, stale_after: u32) -> RoleEvent {
    let mut event = define(id, at, name);
    event.stale_after = Some(stale_after);
    event
}

// #19 r2 (finding 1): the fold is one pass — every assign guard and lease step reads the
// `stale_after` of the definition standing at that event, never the final one; only
// `finish()` judges live/stale at `now` under the final definition.
#[test]
fn an_agent_assign_valid_at_its_instant_stands_after_a_later_shorter_define() {
    // (a) stale_after 60 at the assign (minute 45); a later human define shortens it to 15.
    // Reading the final card would retroactively drop the placement; the standing card keeps it.
    let t0 = NOW - 100 * MIN;
    let cast = fold(
        vec![
            stale_define("a000000000000001", t0, "dev", 60),
            claim("a000000000000002", t0, "dev", "s1"),
            ap(assign_by(
                "a000000000000003",
                t0 + 45 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
            stale_define("a000000000000004", t0 + 50 * MIN, "dev", 15),
        ],
        NOW,
    );
    let placement = role::Placement {
        role: "dev".into(),
        host: "nuc".into(),
    };
    assert!(
        cast.placements.contains(&placement),
        "{:?}",
        cast.placements
    );
    assert!(cast.proposed_placements.contains(&placement));
    assert_eq!(cast.definitions["dev"].stale_after, 15);
}

#[test]
fn an_agent_assign_invalid_at_its_instant_never_stands_after_a_later_longer_define() {
    // (b) stale_after 5 at the assign (minute 10, already stale); a later define lengthens it
    // to 60. Reading the final card would retroactively accept the proposal; it never stands.
    let t0 = NOW - 100 * MIN;
    let cast = fold(
        vec![
            stale_define("a000000000000001", t0, "dev", 5),
            claim("a000000000000002", t0, "dev", "s1"),
            ap(assign_by(
                "a000000000000003",
                t0 + 10 * MIN,
                "dev",
                "nuc",
                "s1",
            )),
            stale_define("a000000000000004", t0 + 20 * MIN, "dev", 60),
        ],
        NOW,
    );
    assert!(cast.placements.is_empty(), "{:?}", cast.placements);
    assert!(cast.proposed_placements.is_empty());
    assert_eq!(cast.definitions["dev"].stale_after, 60);
}

#[test]
fn a_stale_takeover_is_judged_under_the_card_standing_at_the_claim() {
    // (c) stale_after 5 when s2 claims at minute 10: s1 is stale, the takeover stands. A later
    // define lengthening stale_after to 60 does not undo it.
    let t0 = NOW - 100 * MIN;
    let cast = fold(
        vec![
            stale_define("a000000000000001", t0, "dev", 5),
            claim("a000000000000002", t0, "dev", "s1"),
            claim("a000000000000003", t0 + 10 * MIN, "dev", "s2"),
            stale_define("a000000000000004", t0 + 20 * MIN, "dev", 60),
        ],
        NOW,
    );
    let lease = &cast.leases["dev"];
    assert_eq!(lease.session, "s2");
    assert_eq!(lease.claimed_at, (t0 + 10 * MIN).to_string());
    // `finish()` still judges at `now` under the final definition: 90 minutes past s2's claim
    // is stale even at 60.
    assert_eq!(lease.state, LeaseState::Stale);
}

#[test]
fn an_agent_define_after_an_undefine_is_accepted() {
    // (d) The agent-define guard reads the card standing at the event: after an undefine there
    // is none, so the later agent define stands, marked. (Before the undefine it was ignored.)
    let t0 = NOW - 100 * MIN;
    let mut human = define("a000000000000001", t0, "dev");
    human.duties = Some("the human card".into());
    let mut ignored = ap(define("a000000000000002", t0 + 10 * MIN, "dev"));
    ignored.duties = Some("the ignored agent card".into());
    let mut accepted = ap(define("a000000000000004", t0 + 30 * MIN, "dev"));
    accepted.duties = Some("the accepted agent card".into());
    let cast = fold(
        vec![
            human,
            ignored,
            undefine("a000000000000003", t0 + 20 * MIN, "dev"),
            accepted,
        ],
        NOW,
    );
    assert_eq!(
        cast.definitions["dev"].duties.as_deref(),
        Some("the accepted agent card")
    );
    assert!(cast.proposed_definitions.contains("dev"));
    assert_eq!(cast.first_defined_at["dev"], (t0 + 30 * MIN).to_string());
}

#[test]
fn a_lease_carries_the_harness_and_expiry_its_last_seen_event_knows() {
    // The machine-readable `role who` contract (#23): a live lease names the harness the
    // newest claim or renew carried and the instant it goes stale (`last_seen +
    // stale_after`, default 30 minutes with no define).
    let mut claimed = claim("a000000000000001", NOW - 10 * MIN, "dev", "s1");
    claimed.harness = Some("claude-code".into());
    let lease = &fold(vec![claimed], NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.harness.as_deref(), Some("claude-code"));
    assert_eq!(lease.expires_at, Some((NOW + 20 * MIN).to_string()));

    // Past the expiry the holder still stands, judged stale, expiry unchanged.
    let mut claimed = claim("a000000000000002", NOW - 45 * MIN, "dev", "s1");
    claimed.harness = Some("codex".into());
    let lease = &fold(vec![claimed], NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Stale);
    assert_eq!(lease.harness.as_deref(), Some("codex"));
    assert_eq!(lease.expires_at, Some((NOW - 15 * MIN).to_string()));

    // A renew re-bases both on the renew event; a claim that carried no harness leaves
    // the first lease's harness unknown (None), never invented.
    let mut claimed = claim("a000000000000003", NOW - 50 * MIN, "dev", "s1");
    claimed.harness = Some("claude-code".into());
    let mut renewed = renew("a000000000000004", NOW - 5 * MIN, "dev", "s1");
    renewed.harness = Some("kimi".into());
    let lease = &fold(vec![claimed, renewed], NOW).leases["dev"];
    assert_eq!(lease.harness.as_deref(), Some("kimi"));
    assert_eq!(lease.expires_at, Some((NOW + 25 * MIN).to_string()));

    let plain = claim("a000000000000005", NOW - MIN, "dev", "s1");
    let lease = &fold(vec![plain], NOW).leases["dev"];
    assert_eq!(lease.harness, None);

    // A definition's --stale-after moves the expiry the same way it moves live/stale.
    let mut card = define("a000000000000006", NOW - 100 * MIN, "dev");
    card.stale_after = Some(60);
    let claimed = claim("a000000000000007", NOW - 45 * MIN, "dev", "s1");
    let lease = &fold(vec![card, claimed], NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Live);
    assert_eq!(lease.expires_at, Some((NOW + 15 * MIN).to_string()));

    // A released lease has no expiry left to name.
    let claimed = claim("a000000000000008", NOW - 10 * MIN, "dev", "s1");
    let released = release("a000000000000009", NOW - 5 * MIN, "dev", "s1");
    let lease = &fold(vec![claimed, released], NOW).leases["dev"];
    assert_eq!(lease.state, LeaseState::Released);
    assert_eq!(lease.expires_at, None);
}
