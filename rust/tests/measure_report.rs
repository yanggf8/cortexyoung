use cort::measure::*;
use cort::measure_store::{CompactionRow, MeasureStore, SqliteStore, WindowCounts};
use cort::telemetry::{TelemetryEvent, MEASURE_START_MS, SOURCE_COMMAND};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

// 2026-10-19T00:00:00Z is a Monday, the first instant of ISO week 2026-W43.
const MON_W43_MS: i64 = 1_792_368_000_000;
const THU_W43_MS: i64 = 1_792_670_400_000; // 2026-10-22 12:00Z
const FRI_W43_MS: i64 = 1_792_756_800_000; // 2026-10-23 12:00Z
const DAY_MS: i64 = 86_400_000;

fn w(tool_calls: i64, rereads: i64, repeated: i64, lookups: i64, corrections: i64) -> WindowCounts {
    WindowCounts {
        tool_calls,
        rereads,
        repeated_commands: repeated,
        transcript_lookups: lookups,
        human_messages: 0,
        corrections,
    }
}

fn row(machine: &str, uuid: &str, t: i64, pre: WindowCounts, post: WindowCounts) -> CompactionRow {
    CompactionRow {
        machine_id: machine.into(),
        boundary_uuid: uuid.into(),
        session_id: format!("s-{uuid}"),
        time_ms: t,
        project_id: None,
        trigger: "auto".into(),
        pre_tokens: None,
        post_tokens: None,
        pre,
        post,
        post_complete: true,
    }
}

fn store() -> (tempfile::TempDir, SqliteStore) {
    let tmp = tempfile::tempdir().unwrap();
    let s = SqliteStore::open(&tmp.path().join("s.db")).unwrap();
    (tmp, s)
}

fn inputs(now_ms: i64) -> ReportInputs {
    ReportInputs {
        days: 7,
        compaction_days: 30,
        now_ms,
        collection: None,
    }
}

fn gate_event(id: &str, machine: &str, time_ms: i64, command: &str, args: &str) -> TelemetryEvent {
    TelemetryEvent {
        source: SOURCE_COMMAND.into(),
        event_id: id.into(),
        machine_id: machine.into(),
        machine_source: "test".into(),
        project_id: None,
        time_ms: Some(time_ms),
        payload: json!({"command": command, "args_summary": args}).to_string(),
        rowid: None,
    }
}

#[test]
fn report_gate_groups_tags_and_nearest_rank_times() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "host-one", 1).unwrap();
    s.upsert_machine_host("m2", "host-two", 1).unwrap();
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let events = vec![
        gate_event(
            "1",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code","gate":"allow","gate_ms":10}"#,
        ),
        gate_event(
            "2",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code","gate":"deny","gate_ms":"12"}"#,
        ),
        gate_event(
            "3",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code","gate":"timeout","gate_ms":30}"#,
        ),
        gate_event(
            "4",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code","gate":"not_shell"}"#,
        ),
        gate_event(
            "5",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code","gate":"unconfigured","gate_ms":"bad"}"#,
        ),
        gate_event(
            "6",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"claude-code"}"#,
        ),
        gate_event("7", "m1", recent, "hook-suggest", "broken json"),
        gate_event(
            "7b",
            "m1",
            recent,
            "hook-suggest",
            r#"{"v":6,"hook":"no_payload","harness":"unspecified"}"#,
        ),
        gate_event(
            "8",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"codex","gate":"allow","gate_ms":3}"#,
        ),
        gate_event(
            "9",
            "m2",
            recent,
            "hook-suggest",
            r#"{"hook":"fired","harness":"kimi","gate":"deny","gate_ms":40}"#,
        ),
        gate_event(
            "old-start",
            "m1",
            MEASURE_START_MS - 1,
            "hook-suggest",
            r#"{"gate":"allow"}"#,
        ),
        gate_event(
            "old-days",
            "m1",
            MEASURE_START_MS + DAY_MS,
            "hook-suggest",
            r#"{"gate":"allow"}"#,
        ),
        gate_event("other", "m1", recent, "hook-refresh", r#"{"gate":"allow"}"#),
    ];
    s.insert_events(&events).unwrap();
    let v = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(v["gate"]["days"], 7);
    assert_eq!(v["gate"]["total"], 10);
    let hosts = v["gate"]["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 2);
    assert_eq!(hosts[0]["host"], "host-one");
    assert_eq!(hosts[0]["machine_ids"], json!(["m1"]));
    assert_eq!(
        hosts[0]["harnesses"],
        json!([
            {"harness":"claude-code","fires":6,"tags":{"allow":1,"deny":1,"timeout":1,"not_shell":1,"unconfigured":1,"untagged":1},"handed_off":3,"gate_ms":{"p50":12,"p95":30,"max":30}},
            {"harness":"codex","fires":1,"tags":{"allow":1},"handed_off":1,"gate_ms":{"p50":3,"p95":3,"max":3}},
            {"harness":"unknown","fires":1,"tags":{"unparsed":1},"handed_off":0,"gate_ms":{"p50":null,"p95":null,"max":null}},
            {"harness":"unspecified","fires":1,"tags":{"no_payload":1},"handed_off":0,"gate_ms":{"p50":null,"p95":null,"max":null}}
        ])
    );
    assert_eq!(
        hosts[1],
        json!({"host":"host-two","machine_ids":["m2"],"harnesses":[
            {"harness":"kimi","fires":1,"tags":{"deny":1},"handed_off":1,"gate_ms":{"p50":40,"p95":40,"max":40}}
        ]})
    );
    let text = render_report(&v, false);
    assert!(
        text.contains("閘門（最近 7 天）\n\nhost-one  (m1)"),
        "{text}"
    );
    assert!(text.contains("  claude-code  fires 6  handed_off 3（allow 1 deny 1）  timeout 1  gate_ms p50 12 p95 30 max 30  not_shell 1  unconfigured 1  untagged 1"), "{text}");
    assert!(
        text.contains("  codex  fires 1  handed_off 1（allow 1）  gate_ms p50 3 p95 3 max 3"),
        "{text}"
    );
    assert!(
        text.contains("  unknown  fires 1  handed_off 0  gate_ms p50 - p95 - max -  unparsed 1"),
        "{text}"
    );
    assert!(
        text.contains(
            "  unspecified  fires 1  handed_off 0  gate_ms p50 - p95 - max -  no_payload 1"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "host-two  (m2)\n  kimi  fires 1  handed_off 1（deny 1）  gate_ms p50 40 p95 40 max 40"
        ),
        "{text}"
    );
}

#[test]
fn report_gate_keeps_quiet_hosts_and_empty_report() {
    let (_t, mut s) = store();
    let now = MEASURE_START_MS + DAY_MS;
    let empty = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(empty["gate"], json!({"days":7,"total":0,"hosts":[]}));
    assert!(render_report(&empty, false).contains("閘門（最近 7 天）\n這段期間沒有 hook 列"));
    s.upsert_machine_host("quiet", "quiet-host", 1).unwrap();
    let quiet = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(
        quiet["gate"]["hosts"][0],
        json!({"host":"quiet-host","machine_ids":["quiet"],"harnesses":[]})
    );
    assert!(render_report(&quiet, false).contains("quiet-host  (quiet)\n  這段期間沒有 hook 列"));
}

#[test]
fn report_recall_counts_outcomes_stalls_and_net_timings() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "host-one", 1).unwrap();
    s.upsert_machine_host("quiet", "quiet-host", 1).unwrap();
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let ev = |id: &str, args: &str| gate_event(id, "m1", recent, "hook-recall", args);
    let events = vec![
        ev(
            "1",
            r#"{"v":6,"hook":"injected","harness":"claude-code","net":{"dns_ms":16,"connect_ms":56,"tls_ms":146,"response_ms":225}}"#,
        ),
        ev(
            "2",
            r#"{"v":6,"hook":"injected","harness":"claude-code","net":{"dns_ms":798,"connect_ms":50,"tls_ms":140,"response_ms":"bad"}}"#,
        ),
        // A row from before the timings existed contributes no samples.
        ev("3", r#"{"v":6,"hook":"none","harness":"claude-code"}"#),
        ev(
            "4",
            r#"{"v":6,"hook":"remote_timeout","harness":"claude-code","stall":{"phase":"dns","dns_ms":3500}}"#,
        ),
        ev(
            "5",
            r#"{"v":6,"hook":"watchdog","harness":"unknown","stall":{"phase":"budget"}}"#,
        ),
        ev(
            "6",
            r#"{"v":6,"hook":"remote_unreachable","harness":"codex","stall":{"phase":"connect","dns_ms":10,"connect_ms":3000}}"#,
        ),
        ev("7", "broken json"),
        gate_event(
            "other",
            "m1",
            recent,
            "hook-suggest",
            r#"{"hook":"injected","harness":"claude-code"}"#,
        ),
        gate_event(
            "old",
            "m1",
            MEASURE_START_MS - 1,
            "hook-recall",
            r#"{"hook":"injected","harness":"claude-code"}"#,
        ),
    ];
    s.insert_events(&events).unwrap();
    let v = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(v["recall"]["days"], 7);
    assert_eq!(v["recall"]["total"], 7);
    let hosts = v["recall"]["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 2);
    assert_eq!(
        hosts[0]["harnesses"],
        json!([
            {"harness":"claude-code","runs":4,
             "outcomes":{"injected":2,"none":1,"remote_timeout":1},
             "stall_phase":{"dns":1},
             "net":{
                "dns_ms":{"n":2,"p50":16,"p95":798,"max":798},
                "connect_ms":{"n":2,"p50":50,"p95":56,"max":56},
                "tls_ms":{"n":2,"p50":140,"p95":146,"max":146},
                "response_ms":{"n":1,"p50":225,"p95":225,"max":225}}},
            {"harness":"codex","runs":1,"outcomes":{"remote_unreachable":1},
             "stall_phase":{"connect":1},"net":{}},
            {"harness":"unknown","runs":2,"outcomes":{"unparsed":1,"watchdog":1},
             "stall_phase":{"budget":1},"net":{}}
        ])
    );
    assert_eq!(
        hosts[1],
        json!({"host":"quiet-host","machine_ids":["quiet"],"harnesses":[]})
    );
    let text = render_report(&v, false);
    assert!(
        text.contains("recall（最近 7 天）\n\nhost-one  (m1)\n  claude-code  runs 4  injected 2  none 1  remote_timeout 1  stall（dns 1）\n    net ms (n 2)  dns p50 16 p95 798 max 798  connect p50 50 p95 56 max 56  tls p50 140 p95 146 max 146  response p50 225 p95 225 max 225\n  codex  runs 1  remote_unreachable 1  stall（connect 1）\n  unknown  runs 2  unparsed 1  watchdog 1  stall（budget 1）\n"),
        "{text}"
    );
    assert!(
        text.contains("quiet-host  (quiet)\n  這段期間沒有 recall 列"),
        "{text}"
    );
    let (_t2, mut fresh) = store();
    let empty = report(&mut fresh, &inputs(now)).unwrap();
    assert_eq!(empty["recall"], json!({"days":7,"total":0,"hosts":[]}));
    assert!(render_report(&empty, false).contains("recall（最近 7 天）\n這段期間沒有 recall 列"));
}

/// #20 §11 added `globals`/`globals_omitted`/`globals_lifecycle` to the hook-recall usage
/// row; the measure recall section aggregates runs/outcomes/stalls/net timings only, so the
/// new fields move no count: the section reads identically with and without them.
#[test]
fn report_recall_ignores_the_global_lesson_fields() {
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let run = |args: &str| {
        let (_t, mut s) = store();
        s.upsert_machine_host("m1", "host-one", 1).unwrap();
        let ev = gate_event("1", "m1", recent, "hook-recall", args);
        s.insert_events(&[ev]).unwrap();
        report(&mut s, &inputs(now)).unwrap()
    };
    let plain = run(r#"{"v":6,"hook":"injected","harness":"claude-code"}"#);
    let with_globals = run(
        r#"{"v":6,"hook":"injected","harness":"claude-code","globals":3,"globals_omitted":1,"globals_lifecycle":{"due":1,"hidden":2,"unreadable":0},"globals_lifecycle_unreadable":0}"#,
    );
    assert_eq!(with_globals["recall"], plain["recall"]);
    assert_eq!(
        with_globals["recall"]["hosts"][0]["harnesses"][0]["runs"],
        json!(1)
    );
}

#[test]
fn report_questions_counts_verbs_add_outcomes_and_sessions() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "host-one", 1).unwrap();
    s.upsert_machine_host("m2", "host-two", 1).unwrap();
    s.upsert_machine_host("quiet", "quiet-host", 1).unwrap();
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let q = |id: &str, machine: &str, args: &str| gate_event(id, machine, recent, "question", args);
    let r =
        |id: &str, machine: &str, args: &str| gate_event(id, machine, recent, "hook-recall", args);
    let events = vec![
        // claude-code on host-one: one of each add outcome, plus answer and close.
        q(
            "1",
            "m1",
            r#"{"v":1,"verb":"add","harness_declared":"claude-code","outcome":"added","similar_count":0}"#,
        ),
        q(
            "2",
            "m1",
            r#"{"v":1,"verb":"add","harness_declared":"claude-code","outcome":"added","similar_count":2}"#,
        ),
        q(
            "3",
            "m1",
            r#"{"v":1,"verb":"add","harness_declared":"claude-code","outcome":"exists","similar_count":0}"#,
        ),
        // Written before the recording tagged outcomes: no `outcome` field at all.
        q(
            "4",
            "m1",
            r#"{"v":1,"verb":"add","harness_declared":"claude-code"}"#,
        ),
        q(
            "5",
            "m1",
            r#"{"v":1,"verb":"answer","harness_declared":"claude-code"}"#,
        ),
        q(
            "6",
            "m1",
            r#"{"v":1,"verb":"close","harness_declared":"claude-code"}"#,
        ),
        // `list` declares no harness, and this summary does not parse at all.
        q("7", "m1", r#"{"v":1,"verb":"list"}"#),
        q("8", "m1", "broken json"),
        // host-two: a similar add under kimi.
        q(
            "9",
            "m2",
            r#"{"v":1,"verb":"add","harness_declared":"kimi","outcome":"added","similar_count":1}"#,
        ),
        // Another command carrying a verb, and a question row outside the window: both ignored.
        gate_event(
            "other",
            "m1",
            recent,
            "impact",
            r#"{"v":1,"verb":"add","outcome":"added","similar_count":0}"#,
        ),
        gate_event(
            "old",
            "m1",
            MEASURE_START_MS - 1,
            "question",
            r#"{"v":1,"verb":"add","harness_declared":"claude-code","outcome":"added","similar_count":0}"#,
        ),
        // SessionStart recall on host-one: open questions shown, none open, the read dropped,
        // and one row from before the question fields existed (counts no session).
        r(
            "r1",
            "m1",
            r#"{"v":6,"hook":"injected","harness":"claude-code","questions_open":3,"questions_shown":2}"#,
        ),
        r(
            "r2",
            "m1",
            r#"{"v":6,"hook":"injected","harness":"claude-code","questions_open":0,"questions_shown":0}"#,
        ),
        r(
            "r3",
            "m1",
            r#"{"v":6,"hook":"injected","harness":"claude-code","questions":"dropped"}"#,
        ),
        r(
            "r4",
            "m1",
            r#"{"v":6,"hook":"injected","harness":"claude-code"}"#,
        ),
        r(
            "r5",
            "m1",
            r#"{"v":6,"hook":"injected","harness":"codex","questions_open":1,"questions_shown":1}"#,
        ),
        r(
            "r6",
            "m2",
            r#"{"v":6,"hook":"injected","harness":"kimi","questions_open":5,"questions_shown":4}"#,
        ),
    ];
    s.insert_events(&events).unwrap();
    let v = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(v["questions"]["days"], 7);
    // 9 question rows in window (the other command and the old row excluded) plus 5 recall
    // rows carrying question fields (r4 excluded).
    assert_eq!(v["questions"]["total"], 14);
    let hosts = v["questions"]["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 3);
    assert_eq!(
        hosts[0]["harnesses"],
        json!([
            {"harness":"claude-code",
             "commands":{"add":4,"answer":1,"close":1},
             "add_outcomes":{"written":1,"similar":1,"exists":1,"untagged":1},
             "sessions":3,"sessions_with_open":1,"questions_shown":2,"questions_dropped":1},
            {"harness":"codex",
             "commands":{},"add_outcomes":{},
             "sessions":1,"sessions_with_open":1,"questions_shown":1,"questions_dropped":0},
            {"harness":"unknown",
             "commands":{"list":1,"unparsed":1},"add_outcomes":{},
             "sessions":0,"sessions_with_open":0,"questions_shown":0,"questions_dropped":0}
        ])
    );
    assert_eq!(
        hosts[1]["harnesses"],
        json!([
            {"harness":"kimi",
             "commands":{"add":1},"add_outcomes":{"similar":1},
             "sessions":1,"sessions_with_open":1,"questions_shown":4,"questions_dropped":0}
        ])
    );
    assert_eq!(
        hosts[2],
        json!({"host":"quiet-host","machine_ids":["quiet"],"harnesses":[]})
    );
    let text = render_report(&v, false);
    assert!(
        text.contains("questions（最近 7 天）\n\nhost-one  (m1)\n  claude-code  add 4  answer 1  close 1  written 1  similar 1  exists 1  untagged 1  sessions 3  sessions_with_open 1  questions_shown 2  questions_dropped 1\n  codex  sessions 1  sessions_with_open 1  questions_shown 1\n  unknown  list 1  unparsed 1\n"),
        "{text}"
    );
    assert!(
        text.contains("host-two  (m2)\n  kimi  add 1  similar 1  sessions 1  sessions_with_open 1  questions_shown 4\n"),
        "{text}"
    );
    assert!(
        text.contains("quiet-host  (quiet)\n  這段期間沒有 questions 列"),
        "{text}"
    );
    let (_t2, mut fresh) = store();
    let empty = report(&mut fresh, &inputs(now)).unwrap();
    assert_eq!(empty["questions"], json!({"days":7,"total":0,"hosts":[]}));
    assert!(
        render_report(&empty, false).contains("questions（最近 7 天）\n這段期間沒有 questions 列")
    );
}

/// 2c §9/a14: the forgetting section counts use-writes by kind, mark-wrongs and review queue
/// sizes from usage rows only — this store holds nothing but `telemetry_events` (no ledger
/// table exists in it), so the section working at all is the no-ledger-read assertion.
#[test]
fn report_forgetting_counts_use_writes_mark_wrongs_and_review_queues() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "host-one", 1).unwrap();
    s.upsert_machine_host("m2", "host-two", 1).unwrap();
    s.upsert_machine_host("quiet", "quiet-host", 1).unwrap();
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let m = |id: &str, machine: &str, args: &str| gate_event(id, machine, recent, "memory", args);
    let events = vec![
        // Recall hit writes: summed; the plain recall row carries no hit fields and is not
        // selected at all (it contributes zero either way).
        m(
            "1",
            "m1",
            r#"{"v":1,"harness_declared":"claude-code","use_hits_written":3,"use_hits_failed":1}"#,
        ),
        m(
            "2",
            "m1",
            r#"{"v":1,"harness_declared":"claude-code","use_hits_written":2}"#,
        ),
        m("3", "m1", r#"{"v":1,"harness_declared":"claude-code"}"#),
        // `use` writes: two landed (one already standing), one untagged.
        m("4", "m1", r#"{"v":1,"verb":"use","outcome":"used"}"#),
        m(
            "5",
            "m1",
            r#"{"v":1,"verb":"use","outcome":"used","already":true}"#,
        ),
        m("6", "m1", r#"{"v":1,"verb":"use"}"#),
        // Mark-wrongs: two landed, one unchanged, one untagged (written before the tag).
        m(
            "7",
            "m1",
            r#"{"v":1,"verb":"mark-wrong","outcome":"marked_wrong"}"#,
        ),
        m(
            "8",
            "m1",
            r#"{"v":1,"verb":"mark-wrong","outcome":"marked_wrong"}"#,
        ),
        m(
            "9",
            "m1",
            r#"{"v":1,"verb":"mark-wrong","outcome":"unchanged"}"#,
        ),
        m("10", "m1", r#"{"v":1,"verb":"mark-wrong"}"#),
        // Reviews: one carrying the 2c queue fields, one written before them.
        m(
            "11",
            "m1",
            r#"{"v":1,"verb":"review","candidates":5,"components":3,"use_rows_read":120}"#,
        ),
        m("12", "m1", r#"{"v":1,"verb":"review"}"#),
        // host-two: one landed use, one review.
        m("13", "m2", r#"{"v":1,"verb":"use","outcome":"used"}"#),
        m(
            "14",
            "m2",
            r#"{"v":1,"verb":"review","candidates":2,"components":1,"use_rows_read":40}"#,
        ),
        // Another command carrying a forgetting verb, a memory row with no verb and no hit
        // fields, and a mark-wrong outside the window: none is selected.
        gate_event(
            "other",
            "m1",
            recent,
            "question",
            r#"{"v":1,"verb":"use","outcome":"used"}"#,
        ),
        m("status", "m1", r#"{"v":1}"#),
        gate_event(
            "old",
            "m1",
            MEASURE_START_MS - 1,
            "memory",
            r#"{"v":1,"verb":"mark-wrong","outcome":"marked_wrong"}"#,
        ),
    ];
    s.insert_events(&events).unwrap();
    let v = report(&mut s, &inputs(now)).unwrap();
    assert_eq!(v["forgetting"]["days"], 7);
    // 11 selected rows on host-one (the plain recall, status row, other command and old row
    // excluded) plus 2 on host-two.
    assert_eq!(v["forgetting"]["total"], 13);
    let hosts = v["forgetting"]["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 3);
    assert_eq!(
        hosts[0],
        json!({"host":"host-one","machine_ids":["m1"],
            "hit_writes":5,"hit_failed":1,
            "use_writes":2,"use_already":1,"use_untagged":1,
            "mark_wrong":2,"mark_wrong_unchanged":1,"mark_wrong_untagged":1,
            "review_runs":2,"candidates":5,"components":3,"use_rows_read":120})
    );
    assert_eq!(
        hosts[1],
        json!({"host":"host-two","machine_ids":["m2"],
            "hit_writes":0,"hit_failed":0,
            "use_writes":1,"use_already":0,"use_untagged":0,
            "mark_wrong":0,"mark_wrong_unchanged":0,"mark_wrong_untagged":0,
            "review_runs":1,"candidates":2,"components":1,"use_rows_read":40})
    );
    assert_eq!(
        hosts[2],
        json!({"host":"quiet-host","machine_ids":["quiet"],
            "hit_writes":0,"hit_failed":0,
            "use_writes":0,"use_already":0,"use_untagged":0,
            "mark_wrong":0,"mark_wrong_unchanged":0,"mark_wrong_untagged":0,
            "review_runs":0,"candidates":0,"components":0,"use_rows_read":0})
    );
    let text = render_report(&v, false);
    assert!(
        text.contains("forgetting（最近 7 天）\n\nhost-one  (m1)\n  hit_writes 5  hit_failed 1  use_writes 2  use_already 1  use_untagged 1  mark_wrong 2  mark_wrong_unchanged 1  mark_wrong_untagged 1  review_runs 2  candidates 5  components 3  use_rows_read 120\n"),
        "{text}"
    );
    assert!(
        text.contains("host-two  (m2)\n  use_writes 1  review_runs 1  candidates 2  components 1  use_rows_read 40\n"),
        "{text}"
    );
    assert!(
        text.contains("quiet-host  (quiet)\n  這段期間沒有 forgetting 列"),
        "{text}"
    );
    let (_t2, mut fresh) = store();
    let empty = report(&mut fresh, &inputs(now)).unwrap();
    assert_eq!(empty["forgetting"], json!({"days":7,"total":0,"hosts":[]}));
    assert!(render_report(&empty, false)
        .contains("forgetting（最近 7 天）\n這段期間沒有 forgetting 列"));
}

#[test]
fn report_first_section_shows_collection_state() {
    let (_t, mut s) = store();
    let mut input = inputs(FRI_W43_MS);
    input.collection = Some(json!({
        "batch": {"pending": 3, "last_run_ms": 123, "last_ok_ms": 120,
            "upload_pending": true, "failures": {}},
        "health": {"pending": 2, "last_run_ms": 122,
            "unmapped_count": 1, "unmapped_recent": ["missing"]}
    }));
    let value = report(&mut s, &input).unwrap();
    assert_eq!(value["collection"], input.collection.clone().unwrap());
    let text = render_report(&value, false);
    eprintln!(
        "REPORT_FIRST_SECTION\n{}",
        text.split("壓縮（").next().unwrap()
    );
    assert!(text.starts_with("collection:\nbatch "), "{text}");
    assert!(text.contains("\nhealth "), "{text}");
    input.collection = Some(json!({"no_local_state": true}));
    let value = report(&mut s, &input).unwrap();
    assert!(render_report(&value, false).starts_with("collection: no local state\n"));
    input.collection = Some(json!({"unavailable": "cannot locate usage.db"}));
    let value = report(&mut s, &input).unwrap();
    assert!(render_report(&value, false)
        .starts_with("collection: unavailable (cannot locate usage.db)\n"));
}

fn host_json<'a>(v: &'a Value, host: &str) -> &'a Value {
    v["compactions"]["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["host"] == host)
        .unwrap_or_else(|| panic!("no host {host} in {v}"))
}

#[test]
fn report_compaction_section_shows_post_minus_pre() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "h1", 1).unwrap();
    // deltas: rereads 3 / 1, repeated 0 / 3, lookups 2 / 0, corrections 0 / 3
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(10, 2, 1, 0, 1),
        w(10, 5, 1, 2, 1),
    ))
    .unwrap();
    s.upsert_compaction(&row(
        "m1",
        "b",
        THU_W43_MS,
        w(10, 4, 2, 1, 0),
        w(10, 5, 5, 1, 3),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let h = host_json(&v, "h1");
    assert_eq!(h["compactions"], 2);
    assert_eq!(h["no_baseline"], 0);
    let m = &h["metrics"];
    assert_eq!(m["rereads"]["median"].as_f64(), Some(2.0));
    assert_eq!(m["rereads"]["sum"], 4);
    assert_eq!(m["repeated_commands"]["median"].as_f64(), Some(1.5));
    assert_eq!(m["repeated_commands"]["sum"], 3);
    assert_eq!(m["transcript_lookups"]["median"].as_f64(), Some(1.0));
    assert_eq!(m["transcript_lookups"]["sum"], 2);
    assert_eq!(m["corrections"]["median"].as_f64(), Some(1.5));
    assert_eq!(m["corrections"]["sum"], 3);
    let text = render_report(&v, false);
    assert!(text.contains("h1"), "{text}");
}

#[test]
fn zero_length_pre_window_is_counted_apart_not_compared() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "h1", 1).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(0, 0, 0, 0, 0),
        w(10, 9, 9, 9, 9),
    ))
    .unwrap();
    s.upsert_compaction(&row(
        "m1",
        "b",
        THU_W43_MS,
        w(10, 1, 0, 0, 0),
        w(10, 2, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let h = host_json(&v, "h1");
    assert_eq!(h["compactions"], 2);
    assert_eq!(h["no_baseline"], 1);
    assert_eq!(h["metrics"]["rereads"]["sum"], 1);
    assert!(render_report(&v, false).contains("no baseline"));
}

#[test]
fn report_weekly_trend_uses_utc_iso_weeks() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "h1", 1).unwrap();
    // Sunday 23:59:59.999Z is still W42; the next millisecond is W43.
    s.upsert_compaction(&row(
        "m1",
        "a",
        MON_W43_MS - 1,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    s.upsert_compaction(&row(
        "m1",
        "b",
        MON_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 2, 0, 0, 0),
    ))
    .unwrap();
    s.upsert_compaction(&row(
        "m1",
        "c",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 4, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let weeks = host_json(&v, "h1")["weeks"].as_array().unwrap().clone();
    assert_eq!(weeks.len(), 2, "{weeks:?}");
    assert_eq!(weeks[0]["week"], "2026-W42");
    assert_eq!(weeks[0]["compactions"], 1);
    assert_eq!(weeks[0]["rereads"], 1);
    assert_eq!(weeks[1]["week"], "2026-W43");
    assert_eq!(weeks[1]["compactions"], 2);
    assert_eq!(weeks[1]["rereads"], 6);
}

#[test]
fn iso_week_year_boundaries() {
    assert_eq!(iso_week(1_766_966_400_000 - 1), "2025-W52");
    assert_eq!(iso_week(1_766_966_400_000), "2026-W01");
    assert_eq!(iso_week(1_799_020_799_000), "2026-W53");
    assert_eq!(iso_week(1_799_020_800_000), "2027-W01");
    assert_eq!(iso_week(1_735_516_800_000), "2025-W01");
}

#[test]
fn report_without_compactions_says_so() {
    let (_t, mut s) = store();
    // Present but outside the window.
    s.upsert_compaction(&row(
        "m1",
        "old",
        1_788_264_000_000,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    assert_eq!(v["compactions"]["total"], 0);
    assert!(render_report(&v, false).contains("這段期間沒有壓縮"));
}

#[test]
fn unmapped_machine_shown_by_prefix() {
    let (_t, mut s) = store();
    s.upsert_compaction(&row(
        "abcdef1234567890",
        "a",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let h = host_json(&v, "machine abcdef12");
    assert_eq!(h["compactions"], 1);
}

#[test]
fn same_host_two_machines_warns() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "box", 1).unwrap();
    s.upsert_machine_host("m2", "box", 2).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    s.upsert_compaction(&row(
        "m2",
        "b",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let warns = v["warnings"].as_array().unwrap();
    assert!(
        warns.iter().any(|x| {
            let x = x.as_str().unwrap();
            x.contains("box") && x.contains("2 machine ids") && x.contains("m1") && x.contains("m2")
        }),
        "{warns:?}"
    );
    // Both machines are one host row, not two.
    assert_eq!(host_json(&v, "box")["compactions"], 2);
    assert!(render_report(&v, false).contains("2 machine ids"));
}

#[test]
fn renamed_machine_warns() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "old-name", 100).unwrap();
    s.upsert_machine_host("m1", "new-name", 200).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let warns = v["warnings"].as_array().unwrap();
    assert!(
        warns.iter().any(|x| {
            let x = x.as_str().unwrap();
            x.contains("m1")
                && x.contains("2 hosts")
                && x.contains("old-name")
                && x.contains("new-name")
        }),
        "{warns:?}"
    );
    // The latest-seen host wins the row.
    assert_eq!(host_json(&v, "new-name")["compactions"], 1);
}

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn transcript_with_one_compaction() -> String {
    let mut t = String::new();
    for i in 0..3 {
        t.push_str(&line(json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"t","name":"Bash","input":{"command":format!("pre {i}")}}]}})));
    }
    t.push_str(&line(
        json!({"type":"system","subtype":"compact_boundary","uuid":"b-1","sessionId":"sess-1",
        "timestamp":"2026-10-28T00:37:47.345Z","cwd":"/nonexistent/cwd",
        "compactMetadata":{"trigger":"auto","preTokens":100,"postTokens":10}}),
    ));
    t.push_str(&line(json!({"type":"assistant","message":{"content":[
        {"type":"tool_use","id":"t","name":"Bash","input":{"command":"post"}}]}})));
    t
}

struct Rec {
    _tmp: tempfile::TempDir,
    input: RecordInputs,
}

fn rec_env() -> Rec {
    let tmp = tempfile::tempdir().unwrap();
    let projects = tmp.path().join("projects");
    fs::create_dir_all(projects.join("p1")).unwrap();
    fs::write(
        projects.join("p1/sess-1.jsonl"),
        transcript_with_one_compaction(),
    )
    .unwrap();
    let input = RecordInputs {
        projects_dir: projects,
        marks_path: tmp.path().join("marks.json"),
        machine_id: "m1".into(),
        host: "box".into(),
        cort_commit: "0123456789abcdef0123456789abcdef01234567".into(),
        now_ms: cort::telemetry::MEASURE_START_MS,
        events: None,
        health: None,
    };
    Rec { _tmp: tmp, input }
}

#[test]
fn record_writes_and_moves_watermark() {
    let (_t, mut s) = store();
    let r = rec_env();
    let out = record(&mut s, &r.input).unwrap();
    assert_eq!(out, RecordOutcome::Uploaded);
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
    let hosts = s.machine_hosts().unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].host, "box");
    assert_eq!(hosts[0].last_seen_ms, cort::telemetry::MEASURE_START_MS);
    // The writes succeeded, so the watermark moved.
    assert!(r.input.marks_path.exists());
}

#[test]
fn machine_host_starts_at_restart_instant() {
    let (_t, mut store) = store();
    let mut rec = rec_env();
    rec.input.now_ms = cort::telemetry::MEASURE_START_MS - 1;
    record(&mut store, &rec.input).unwrap();
    assert!(store.machine_hosts().unwrap().is_empty());
    rec.input.now_ms = cort::telemetry::MEASURE_START_MS;
    record(&mut store, &rec.input).unwrap();
    assert_eq!(store.machine_hosts().unwrap().len(), 1);
}

#[test]
fn record_is_idempotent() {
    let (_t, mut s) = store();
    let r = rec_env();
    assert_eq!(record(&mut s, &r.input).unwrap(), RecordOutcome::Uploaded);
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
    // A second run is idempotent.
    assert_eq!(record(&mut s, &r.input).unwrap(), RecordOutcome::Uploaded);
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
}

#[test]
fn color_only_when_asked() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "h1", 1).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    assert!(!render_report(&v, false).contains('\u{1b}'));
    assert!(render_report(&v, true).contains('\u{1b}'));
}

fn cort_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cort"))
}

#[test]
fn record_without_config_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    for d in [&data, &home, &cache] {
        fs::create_dir_all(d).unwrap();
    }
    let out = Command::new(cort_bin())
        .args(["measure", "record"])
        .env("CORT_MEMORY_DIR", &data)
        .env("HOME", &home)
        .env("CORT_CACHE_DIR", &cache)
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("cort measure configure"), "{stdout}");
    let left: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "record left behind {left:?}");
}

#[test]
fn same_host_warns_even_after_one_machine_was_renamed() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "A", 100).unwrap();
    s.upsert_machine_host("m1", "B", 200).unwrap();
    s.upsert_machine_host("m2", "A", 150).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(5, 0, 0, 0, 0),
        w(5, 1, 0, 0, 0),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    let warns: Vec<&str> = v["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert!(
        warns.iter().any(|x| x.contains("host A")
            && x.contains("2 machine ids")
            && x.contains("m1")
            && x.contains("m2")),
        "{warns:?}"
    );
    assert!(
        warns
            .iter()
            .any(|x| x.contains("machine m1") && x.contains("2 hosts")),
        "{warns:?}"
    );
}

#[test]
fn recorded_host_without_compactions_still_gets_a_section() {
    let (_t, mut s) = store();
    s.upsert_machine_host("m1", "busy", 1).unwrap();
    s.upsert_machine_host("m2", "quiet", 2).unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        THU_W43_MS,
        w(10, 2, 1, 0, 1),
        w(10, 5, 1, 2, 1),
    ))
    .unwrap();
    let v = report(&mut s, &inputs(FRI_W43_MS)).unwrap();
    assert_eq!(v["compactions"]["total"], 1);
    let quiet = host_json(&v, "quiet");
    assert_eq!(quiet["compactions"], 0);
    assert_eq!(quiet["compared"], 0);
    assert_eq!(quiet["machine_ids"], json!(["m2"]));
    assert!(quiet["weeks"].as_array().unwrap().is_empty());
    assert_eq!(host_json(&v, "busy")["compactions"], 1);
    let text = render_report(&v, false);
    let quiet_at = text.find("quiet").unwrap();
    assert!(
        text[quiet_at..].contains("這段期間沒有壓縮"),
        "empty host must say so under its own section: {text}"
    );
    assert!(
        !text[..text.find("quiet").unwrap()].contains("這段期間沒有壓縮"),
        "the busy host must not claim it: {text}"
    );
}

#[test]
fn record_surfaces_scan_summary() {
    let (_t, mut s) = store();
    let r = rec_env();
    let mut body = fs::read_to_string(r.input.projects_dir.join("p1/sess-1.jsonl")).unwrap();
    body.push_str("not json\n{\"type\":\"brand-new-thing\"}\n");
    fs::write(r.input.projects_dir.join("p1/sess-1.jsonl"), body).unwrap();
    let (scan, outcome) = record_with_scan(&mut s, &r.input).unwrap();
    assert_eq!(outcome, RecordOutcome::Uploaded);
    assert_eq!(
        scan.to_json(),
        json!({"files_seen": 1, "files_scanned": 1, "compactions": 1,
            "skipped_lines": 1, "unknown_type_lines": 1, "progress": "rebuilt"})
    );
}

// ---------------------------------------------------------------------------------------------
// record + events: the event step may fail without costing the compaction record
// ---------------------------------------------------------------------------------------------

fn usage_db_with_rows(dir: &Path) -> PathBuf {
    let path = dir.join("usage.db");
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(include_str!("../src/usage_schema.sql"))
        .unwrap();
    c.execute_batch(
        "INSERT INTO command_log (id,ts,project_id,machine_id,machine_source,command,args_summary,status,bytes_out)
         VALUES (1,1793116800000,NULL,'m1','env','impact','a','ok',1)",
    )
    .unwrap();
    path
}

fn with_events(r: &mut Rec, usage_db: PathBuf) {
    r.input.events = Some(cort::telemetry::UploadInputs {
        usage_db,
        cost_dir: r._tmp.path().join("no-cost"),
        progress_path: r._tmp.path().join("measure-progress.json"),
        machine_id: "m1".into(),
    });
}

#[test]
fn record_uploads_events_without_marker() {
    let (_t, mut s) = store();
    let mut r = rec_env();
    let db = usage_db_with_rows(r._tmp.path());
    with_events(&mut r, db);
    let (scan, outcome) = record_with_scan(&mut s, &r.input).unwrap();
    assert_eq!(outcome, RecordOutcome::Uploaded);
    assert_eq!(scan.compactions, 1);
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
    let events = scan.to_json()["events"].clone();
    assert_eq!(events["status"], "uploaded", "{events}");
    assert_eq!(s.remote_ids("m1", "cort_command").unwrap().len(), 1);
}

#[test]
fn record_continues_when_build_stamp_fails() {
    let (tmp, mut s) = store();
    rusqlite::Connection::open(tmp.path().join("s.db"))
        .unwrap()
        .execute("DROP TABLE machine_builds", [])
        .unwrap();
    let mut r = rec_env();
    let db = usage_db_with_rows(r._tmp.path());
    with_events(&mut r, db.clone());
    r.input.health = Some(db);
    let (scan, outcome) = record_with_scan(&mut s, &r.input).unwrap();
    assert_eq!(outcome, RecordOutcome::Uploaded);
    assert!(scan.to_json()["build_stamp_error"]
        .as_str()
        .unwrap()
        .contains("no such table: machine_builds"));
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
    assert_eq!(s.remote_ids("m1", "cort_command").unwrap().len(), 1);
    assert_eq!(scan.to_json()["events"]["status"], "uploaded");
    assert_eq!(scan.to_json()["health"]["status"], "uploaded");
    assert!(r.input.marks_path.exists());
}

#[test]
fn record_keeps_compactions_when_events_fail() {
    let (_t, mut s) = store();
    let mut r = rec_env();
    let bad = r._tmp.path().join("usage.db");
    fs::write(&bad, "this is not a sqlite file").unwrap();
    let mut progress = cort::measure_progress::Progress::default();
    progress.compactions_complete = true;
    progress.set_watermark("m1", "cort_command", 0, "stale".into());
    progress
        .save(&r.input.marks_path.with_file_name("measure-progress.json"))
        .unwrap();
    with_events(&mut r, bad);
    let (scan, outcome) = record_with_scan(&mut s, &r.input).unwrap();
    assert!(matches!(
        outcome,
        RecordOutcome::UploadFailed {
            kind: cort::collect::ErrorKind::Storage,
            ..
        }
    ));
    assert_eq!(s.compactions_since(0).unwrap().len(), 1);
    assert_eq!(scan.to_json()["events"]["status"], "failed");
    let (_, again) = cort::measure::record_with_scan_until(&mut s, &r.input, || {
        Err("run deadline exceeded".into())
    })
    .unwrap();
    assert!(matches!(
        again,
        RecordOutcome::UploadFailed {
            kind: cort::collect::ErrorKind::Storage,
            ..
        }
    ));
}

#[test]
fn record_uploads_events() {
    let (_t, mut s) = store();
    let mut r = rec_env();
    let db = usage_db_with_rows(r._tmp.path());
    let mut progress = cort::measure_progress::Progress::default();
    progress.compactions_complete = true;
    progress.set_watermark("m1", "cort_command", 0, "stale".into());
    progress
        .save(&r.input.marks_path.with_file_name("measure-progress.json"))
        .unwrap();
    with_events(&mut r, db);
    let (scan, outcome) = record_with_scan(&mut s, &r.input).unwrap();
    assert_eq!(outcome, RecordOutcome::Uploaded);
    let events = scan.to_json()["events"].clone();
    assert_eq!(events["status"], "uploaded");
    assert_eq!(events["inserted"], 1);
    assert_eq!(
        match cort::measure_progress::load(
            &r.input.marks_path.with_file_name("measure-progress.json")
        ) {
            cort::measure_progress::Load::Loaded(p) =>
                p.watermark("m1", "cort_command").map(|w| w.rowid),
            _ => None,
        },
        Some(1)
    );
}

#[test]
fn record_without_events_input_has_no_events_key() {
    let (_t, mut s) = store();
    let r = rec_env();
    let (scan, _) = record_with_scan(&mut s, &r.input).unwrap();
    assert!(scan.to_json().get("events").is_none());
}

#[test]
fn a_failing_remote_read_is_an_error_not_a_zero_report() {
    use cort::remote::{RemoteError, SqliteTransport, Transport};
    use std::sync::Arc;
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
    let transport = Arc::new(SqliteTransport::new().unwrap());
    let mut s = cort::measure_store::RemoteStore::with_transport(
        "libsql://test.invalid",
        "test-token",
        Box::new(Shared(transport.clone())),
        true,
    )
    .unwrap();
    transport.fail_next_code("BLOCKED");
    let err = report(&mut s, &inputs(FRI_W43_MS)).unwrap_err();
    assert_eq!(cort::measure_store::remote_error_kind(&err), "blocked");
    assert!(!err.contains("test-token"));
}

#[test]
fn status_lean_lists_progress_and_remote_state() {
    let ok = json!({"progress":"loaded","remote":{"missing_indexes":["a","b"]}});
    let text = render_status(&ok);
    assert!(text.contains("progress=loaded\n"), "{text}");
    assert!(text.contains("remote missing_indexes=a,b\n"), "{text}");
    let bad = json!({"progress":"missing","remote":{"error":"blocked"}});
    let text = render_status(&bad);
    assert!(text.contains("progress=missing\n"), "{text}");
    assert!(text.contains("remote error=blocked\n"), "{text}");
}

fn bare_cli(args: &[&str]) -> (std::process::Output, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let (data, home, cache) = (
        tmp.path().join("data"),
        tmp.path().join("home"),
        tmp.path().join("cache"),
    );
    for d in [&data, &home, &cache] {
        fs::create_dir_all(d).unwrap();
    }
    let out = Command::new(cort_bin())
        .args(args)
        .env("CORT_MEMORY_DIR", &data)
        .env("HOME", &home)
        .env("CORT_CACHE_DIR", &cache)
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    (out, tmp)
}

fn configured_cli(
    data: &Path,
    home: &Path,
    cache: &Path,
    args: &[&str],
) -> (std::process::Output, std::time::Duration) {
    let started = std::time::Instant::now();
    let out = Command::new(cort_bin())
        .args(args)
        .env("CORT_MEMORY_DIR", data)
        .env("HOME", home)
        .env("CORT_CACHE_DIR", cache)
        .env("CORT_COLLECT_NET_TIMEOUT_SECS", "1")
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    (out, started.elapsed())
}

#[test]
fn measure_refuses_memory_database_before_open() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    for path in [&data, &home, &cache] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(
        data.join("turso-measure.json"),
        r#"{"url":"libsql://127.0.0.1:1","token":"test"}"#,
    )
    .unwrap();
    fs::write(
        data.join("turso-memory.json"),
        r#"{"url":"turso://127.0.0.1/","token":"test"}"#,
    )
    .unwrap();
    for (args, code) in [
        (&["measure", "status"][..], "measure_error"),
        (&["measure", "report", "--json"][..], "measure_error"),
    ] {
        let (out, elapsed) = configured_cli(&data, &home, &cache, args);
        assert!(!out.status.success(), "{args:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["error"], code, "{args:?} {value}");
        assert_eq!(
            value["detail"]["message"],
            "the measure config names the memory database (127.0.0.1); measurement needs its own database",
            "{args:?} {value}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{args:?} {elapsed:?}"
        );
        assert!(!data.join("locks/turso-measure").exists());
    }
    assert_eq!(
        cort::collect::classify_error(
            "the measure config names the memory database (127.0.0.1); measurement needs its own database"
        ),
        cort::collect::ErrorKind::Storage
    );
}

#[test]
fn measure_different_or_missing_memory_config_does_not_refuse() {
    for memory_url in [Some("libsql://other.invalid"), None, Some("malformed")] {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        let cache = tmp.path().join("cache");
        for path in [&data, &home, &cache] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(
            data.join("turso-measure.json"),
            r#"{"url":"libsql://127.0.0.1:1","token":"test"}"#,
        )
        .unwrap();
        if let Some(url) = memory_url {
            let contents = if url == "malformed" {
                "not JSON".to_string()
            } else {
                json!({"url":url,"token":"test"}).to_string()
            };
            fs::write(data.join("turso-memory.json"), contents).unwrap();
        }
        let (out, elapsed) = configured_cli(&data, &home, &cache, &["measure", "status"]);
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            !value
                .to_string()
                .contains("measure config names the memory database"),
            "{memory_url:?} {value}"
        );
        assert!(elapsed < std::time::Duration::from_secs(5));
    }
}

#[test]
fn removed_and_unconfigured_measure_commands() {
    for removed in ["sync", "copy-events", "import-audit", "verify"] {
        let (out, _t) = bare_cli(&["measure", removed]);
        assert!(!out.status.success());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["error"], "unknown_command", "{v}");
        assert!(v["detail"]["message"]
            .as_str()
            .unwrap()
            .contains(&format!("unrecognized subcommand '{removed}'")));
    }

    for (args, code) in [
        (&["measure", "report"][..], "measure_error"),
        (&["measure", "status"][..], "measure_not_configured"),
    ] {
        let (out, _t) = bare_cli(args);
        assert!(!out.status.success());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["error"], code, "{args:?} {v}");
    }
}

const COMMIT_A: &str = "0123456789abcdef0123456789abcdef01234567";
const COMMIT_B: &str = "fedcba9876543210fedcba9876543210fedcba98";

/// Which build a machine runs is a reading, not a ledger claim: on 2026-12-07 a hand-kept claim
/// said i51149R3050 was not upgraded ten days after it had been. Each `measure` run stamps its
/// own commit, so an upgrade reads as a new row with a first-seen time, and the commit before it
/// stays visible.
#[test]
fn record_stamps_the_build_and_the_report_dates_the_upgrade() {
    let (_t, mut s) = store();
    let mut rec = rec_env();
    let t0 = MEASURE_START_MS;
    for (commit, at) in [
        (COMMIT_A, t0),
        (COMMIT_A, t0 + DAY_MS),
        (COMMIT_B, t0 + 2 * DAY_MS),
        (COMMIT_B, t0 + 3 * DAY_MS),
    ] {
        rec.input.cort_commit = commit.into();
        rec.input.now_ms = at;
        record(&mut s, &rec.input).unwrap();
    }
    // A machine seen only by a binary older than the stamp: a host row and no build row.
    s.upsert_machine_host("m0", "old-box", t0).unwrap();

    let v = report(&mut s, &inputs(t0 + 3 * DAY_MS)).unwrap();
    let machines = v["builds"]["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 2, "{v:#}");
    let current = &machines[0];
    assert_eq!(current["host"], "box");
    assert_eq!(current["commit"], COMMIT_B);
    assert_eq!(current["previous"], COMMIT_A);
    assert_eq!(current["first_seen"], format_utc(t0 + 2 * DAY_MS));
    assert_eq!(current["last_seen"], format_utc(t0 + 3 * DAY_MS));
    let old = &machines[1];
    assert_eq!(old["host"], "old-box");
    assert!(old["commit"].is_null(), "never a guessed commit: {old}");

    let text = render_report(&v, false);
    assert!(text.contains("cort fedcba98"), "{text}");
    assert!(text.contains("（之前 01234567）"), "{text}");
    assert!(
        text.contains("cort 未知（binary 早於 commit 戳記）"),
        "{text}"
    );
}

/// A database no v3 binary has written to has no `machine_builds`; the report must say it could
/// not read the builds rather than print an empty section that reads as "no machine".
#[test]
fn an_unreadable_builds_table_is_reported_not_emptied() {
    let (tmp, mut s) = store();
    s.upsert_machine_host("m1", "box", MEASURE_START_MS)
        .unwrap();
    s.upsert_compaction(&row(
        "m1",
        "a",
        MEASURE_START_MS,
        w(1, 0, 0, 0, 0),
        w(1, 0, 0, 0, 0),
    ))
    .unwrap();
    rusqlite::Connection::open(tmp.path().join("s.db"))
        .unwrap()
        .execute("DROP TABLE machine_builds", [])
        .unwrap();
    let v = report(&mut s, &inputs(MEASURE_START_MS)).unwrap();
    assert!(
        v["builds"]["unavailable"]
            .as_str()
            .unwrap()
            .contains("no such table: machine_builds"),
        "{v}"
    );
    assert_eq!(v["compactions"]["total"], 1);
    assert_eq!(v["compactions"]["hosts"][0]["host"], "box");
    assert_eq!(v["gate"]["total"], 0);
    assert_eq!(v["recall"]["total"], 0);
    let text = render_report(&v, false);
    assert!(text.contains("no such table: machine_builds"), "{text}");
}

#[test]
fn short_commit_keeps_dirty_and_unknown() {
    assert_eq!(cort::short_commit(COMMIT_A), "01234567");
    assert_eq!(
        cort::short_commit(&format!("{COMMIT_A}-dirty")),
        "01234567-dirty"
    );
    assert_eq!(cort::short_commit("unknown"), "unknown");
}

// --- ilogpipe grading (#22): advisory, fail-open, fake only (no real endpoint) ---------------

const PLANTED_SECRET: &str = "PLANTED-SECRET-DO-NOT-EXFILTRATE";

/// A report with one warning (a host counted under two machine ids) and planted secret strings
/// in places the report reads past: a compaction's session id and a gate event's args summary.
fn report_with_warning_and_secrets() -> (tempfile::TempDir, Value) {
    let (t, mut s) = store();
    s.upsert_machine_host("m1", "shared-host", 1).unwrap();
    s.upsert_machine_host("m2", "shared-host", 1).unwrap();
    let now = MEASURE_START_MS + 10 * DAY_MS;
    let recent = now - DAY_MS;
    let mut secret_row = row("m1", "u1", recent, w(1, 0, 0, 0, 0), w(1, 0, 0, 0, 0));
    secret_row.session_id = PLANTED_SECRET.into();
    secret_row.project_id = Some(PLANTED_SECRET.into());
    s.upsert_compaction(&secret_row).unwrap();
    s.insert_events(&[gate_event(
        "g1",
        "m1",
        recent,
        "hook-suggest",
        PLANTED_SECRET,
    )])
    .unwrap();
    let v = report(&mut s, &inputs(now)).unwrap();
    (t, v)
}

fn fake_ilogpipe_command(envs: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake_ilogpipe"));
    command.arg("--json").env_clear().envs(envs.iter().copied());
    command
}

#[test]
fn ilogpipe_input_carries_only_the_printed_aggregates_and_is_capped() {
    let (_t, v) = report_with_warning_and_secrets();
    assert_eq!(v["warnings"].as_array().unwrap().len(), 1);
    let input = ilogpipe_input(&v);
    assert!(input.contains("2 machine ids"), "{input}");
    assert!(input.contains("shared-host"), "{input}");
    assert!(input.contains("gate days=7"), "{input}");
    assert!(input.contains("compactions days=30 total=1"), "{input}");
    assert!(
        !input.contains(PLANTED_SECRET),
        "only the printed aggregates may reach ilogpipe: {input}"
    );
    assert!(input.len() <= ILOGPIPE_INPUT_CAP);
    // The cap cuts at a char boundary even when a warning line is huge.
    let huge = json!({"warnings": ["警告".repeat(5000)]});
    let capped = ilogpipe_input(&huge);
    assert!(capped.len() <= ILOGPIPE_INPUT_CAP, "{}", capped.len());
}

#[test]
fn ilogpipe_happy_path_grades_the_report_and_only_the_aggregates_were_sent() {
    let (t, v) = report_with_warning_and_secrets();
    let answer = t.path().join("answer.json");
    let stdin_seen = t.path().join("stdin.txt");
    fs::write(
        &answer,
        r#"{"verdict":"ATTENTION","confidence":0.87,"probabilities":{"ATTENTION":0.87},"model":"fake-model","truncated":true,"reason":"two machine ids\non one host"}"#,
    )
    .unwrap();
    let grading = run_ilogpipe_grade(
        fake_ilogpipe_command(&[
            ("FAKE_ILOGPIPE_JSON", answer.to_str().unwrap()),
            ("FAKE_ILOGPIPE_STDIN", stdin_seen.to_str().unwrap()),
        ]),
        &ilogpipe_input(&v),
        std::time::Duration::from_secs(5),
    )
    .expect("a judged answer grades");
    assert!(grading.starts_with("ilogpipe: ATTENTION"), "{grading}");
    assert!(grading.contains("confidence=0.87"), "{grading}");
    assert!(grading.contains("truncated"), "{grading}");
    assert!(
        grading.contains("reason: two machine ids on one host"),
        "{grading}"
    );
    let mut text = render_report(&v, false);
    text.push_str(&grading);
    text.push('\n');
    assert!(text.contains("ilogpipe: ATTENTION"), "{text}");
    let sent = fs::read_to_string(&stdin_seen).unwrap();
    assert!(sent.contains("2 machine ids"), "{sent}");
    assert!(
        !sent.contains(PLANTED_SECRET),
        "the fake received more than the aggregates: {sent}"
    );
}

#[test]
fn ilogpipe_every_failure_degrades_to_no_grading_line() {
    let (_t, v) = report_with_warning_and_secrets();
    let input = ilogpipe_input(&v);
    let before = render_report(&v, false);
    let bound = std::time::Duration::from_secs(5);
    // Absent binary: spawn fails, like an ilogpipe that is not on PATH.
    assert_eq!(
        run_ilogpipe_grade(
            Command::new("ilogpipe-no-such-binary-anywhere"),
            &input,
            bound
        ),
        None
    );
    // A caller with no grading line prints the report unchanged.
    let unchanged = run_ilogpipe_grade(
        Command::new("ilogpipe-no-such-binary-anywhere"),
        &input,
        bound,
    )
    .map_or_else(|| before.clone(), |g| format!("{before}{g}\n"));
    assert_eq!(unchanged, before);
    for (label, envs, body) in [
        ("exit 3", vec![("FAKE_ILOGPIPE_EXIT", "3")], None),
        ("bad json", vec![], Some("not json at all")),
        ("missing verdict", vec![], Some(r#"{"confidence":0.5}"#)),
        ("unknown verdict", vec![], Some(r#"{"verdict":"SHRUG"}"#)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut owned: Vec<(String, String)> = envs
            .iter()
            .map(|(k, val)| (k.to_string(), val.to_string()))
            .collect();
        if let Some(body) = body {
            let answer = dir.path().join("answer.json");
            fs::write(&answer, body).unwrap();
            owned.push(("FAKE_ILOGPIPE_JSON".into(), answer.to_str().unwrap().into()));
        }
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, val)| (k.as_str(), val.as_str()))
            .collect();
        assert_eq!(
            run_ilogpipe_grade(fake_ilogpipe_command(&refs), &input, bound),
            None,
            "{label}"
        );
    }
}

#[test]
fn ilogpipe_timeout_is_bounded_and_degrades() {
    let (_t, v) = report_with_warning_and_secrets();
    let started = std::time::Instant::now();
    let grading = run_ilogpipe_grade(
        fake_ilogpipe_command(&[("FAKE_ILOGPIPE_HANG", "1")]),
        &ilogpipe_input(&v),
        std::time::Duration::from_millis(200),
    );
    assert_eq!(grading, None);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the bound was not honoured: {:?}",
        started.elapsed()
    );
}

#[test]
fn ilogpipe_timeout_configuration_matches_the_board_call_shape() {
    for raw in [
        None,
        Some("bad"),
        Some("-1"),
        Some("0"),
        Some("18446744073709551616"),
    ] {
        assert_eq!(ilogpipe_timeout(raw), std::time::Duration::from_secs(10));
    }
    assert_eq!(
        ilogpipe_timeout(Some("250")),
        std::time::Duration::from_millis(250)
    );
    assert_eq!(
        ilogpipe_timeout(Some("18446744073709551615")),
        std::time::Duration::from_secs(10)
    );
}
