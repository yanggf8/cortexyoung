//! Tests for the wake seed's pure core (`cort::snap_seed`), against a pinned `now`. Every
//! fixture is built from the redacted real transcript shapes in ticket i19-t2: the structure is
//! kept field for field, with ids and task ids made consistent. The one TZ-sensitive assertion
//! (the wake-up text's `HH:MM`) lives in its own binary, `snap_seed_tz.rs`, which sets `TZ`
//! before anything reads a local time.

use cort::handoff::MAX_ITEM_TEXT;
use cort::snap_seed::{
    apply, resolve_note, scan, Counts, ItemKind, Note, Seed, SeedItem, Window, MAX_SEED_BYTES,
};
use serde_json::{json, Map, Value};

const SESSION: &str = "b18f0c2d-1111-4222-8333-000000000001";
const TS: &str = "2026-12-10T01:02:03.456Z";
/// `TS` as ns since the epoch (2026-12-10 is day 20797; 1_796_860_800 s + 3_723.456 s).
const TS_NS: i64 = 1_796_864_523_456_000_000;
const NOW: i64 = TS_NS;
/// `TS` + 1500 s, the fire time of a `ScheduleWakeup` with `delaySeconds: 1500` on a `TS` line.
const FIRE_1500: i64 = 1_796_866_023_456_000_000;

// ---------------------------------------------------------------------------------------------
// Fixtures: the redacted shapes of ticket i19-t2, structure kept.
// ---------------------------------------------------------------------------------------------

/// The `bg-start` shape. `description` is the Bash tool_use's optional `input.description`
/// (absent in the captured shape itself; 94.2% of real calls carry one, §3.2).
fn bg_start_line(id: &str, command: &str, description: Option<&str>, ts: &str) -> String {
    let mut input = json!({"command": command, "run_in_background": true});
    if let Some(description) = description {
        input["description"] = json!(description);
    }
    let mut wire = Map::new();
    wire.insert(id.to_string(), input.clone());
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a001",
        "isSidechain": false,
        "message": {
            "model": "claude-fable-5-2",
            "id": "msg_018Z9KPHEBRzuU2JZ7Wp7eFr",
            "type": "message",
            "role": "assistant",
            "content": [
                {
                    "type": "tool_use",
                    "id": id,
                    "name": "Bash",
                    "input": input,
                    "caller": {"type": "tool"}
                }
            ],
            "container": null,
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "stop_details": null,
            "usage": {
                "input_tokens": 2,
                "cache_creation_input_tokens": 2580,
                "cache_read_input_tokens": 190431,
                "output_tokens": 385,
                "output_tokens_details": {"thinking_tokens": 70},
                "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                "service_tier": "standard",
                "cache_creation": {
                    "ephemeral_1h_input_tokens": 2580,
                    "ephemeral_5m_input_tokens": 0
                },
                "inference_geo": "US",
                "iterations": [
                    {
                        "input_tokens": 2,
                        "output_tokens": 385,
                        "cache_read_input_tokens": 190431,
                        "cache_creation_input_tokens": 2580,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": 0,
                            "ephemeral_1h_input_tokens": 2580
                        },
                        "type": "assistant"
                    }
                ],
                "speed": 31.4,
                "fallback_credit": null
            },
            "input_transformations": [],
            "diagnostics": null,
            "context_management": null
        },
        "toolInputStreamMs": 1562,
        "wireToolInputs": Value::Object(wire),
        "serverClassifierRequest": "cls_01",
        "apiBlockIndex": 2,
        "requestId": "req_01",
        "requestRef": "ref_01",
        "requestedModel": "claude-fable-5-2",
        "promptCacheRequested": "none",
        "type": "assistant",
        "uuid": "a1111111-1111-4222-8333-0000000000a1",
        "timestamp": ts,
        "advisorModel": null,
        "effort": "high",
        "perTurnEffort": "high",
        "madeBy": "claude-code",
        "session_id": SESSION,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser",
        "dataFlowOn": true
    })
    .to_string()
}

/// The `bg-result` shape.
fn bg_result_line(
    tool_use_id: &str,
    task_id: &str,
    output_path: &str,
    is_error: bool,
    ts: &str,
) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a002",
        "isSidechain": false,
        "promptId": "promp_01",
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {
                    "tool_use_id": tool_use_id,
                    "type": "tool_result",
                    "content": format!("Background task {task_id} started"),
                    "is_error": is_error
                }
            ]
        },
        "uuid": "b2222222-1111-4222-8333-0000000000b2",
        "timestamp": ts,
        "toolUseResult": {
            "stdout": "started",
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "noOutputExpected": false,
            "backgroundTaskId": task_id,
            "backgroundOutputPath": output_path,
            "backgroundCwdHint": "/home/user/proj"
        },
        "sandboxed": false,
        "sourceToolAssistantUUID": "a1111111-1111-4222-8333-0000000000a1",
        "toolResultScreened": false,
        "permissionDecision": {
            "decision": "allow",
            "source": "default",
            "reasonType": "none"
        },
        "session_id": SESSION,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser",
        "dataFlowOn": true
    })
    .to_string()
}

/// A user line whose content holds several `tool_result`s (parallel tool calls answered in one
/// message), sharing the one line-level `toolUseResult` -- the shape that cannot say which
/// result it answers. `entries` are `(tool_use_id, is_error)` pairs. Constructed for the r2
/// rules, on the bg-result shape's structure.
fn multi_result_line(entries: &[(&str, bool)], task_id: &str, ts: &str) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000000a",
        "isSidechain": false,
        "promptId": "promp_02",
        "type": "user",
        "message": {
            "role": "user",
            "content": entries
                .iter()
                .map(|(tool_use_id, is_error)| {
                    json!({
                        "tool_use_id": tool_use_id,
                        "type": "tool_result",
                        "content": "done",
                        "is_error": is_error
                    })
                })
                .collect::<Vec<_>>()
        },
        "uuid": "b2222222-1111-4222-8333-0000000000b3",
        "timestamp": ts,
        "toolUseResult": {
            "stdout": "started",
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "noOutputExpected": false,
            "backgroundTaskId": task_id,
            "backgroundOutputPath": format!("/tmp/out/{task_id}.log"),
            "backgroundCwdHint": "/home/user/proj"
        },
        "sandboxed": false,
        "sourceToolAssistantUUID": "a1111111-1111-4222-8333-0000000000a1",
        "toolResultScreened": false,
        "session_id": SESSION,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser",
        "dataFlowOn": true
    })
    .to_string()
}

/// The `notification` shape; `status: None` omits the `<status>` line entirely.
fn notification_line(task_id: &str, status: Option<&str>, ts: &str) -> String {
    let mut content = format!(
        "<task-notification>\n<task-id>{task_id}</task-id>\n\
         <tool-use-id>toolu_01</tool-use-id>\n<output-file>/tmp/out/{task_id}</output-file>\n"
    );
    if let Some(status) = status {
        content.push_str(&format!("<status>{status}</status>\n"));
    }
    content.push_str("<summary>Background task ended</summary>\n</task-notification>");
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a003",
        "isSidechain": false,
        "promptId": "promp_01",
        "type": "user",
        "message": {"role": "user", "content": content},
        "uuid": "c3333333-1111-4222-8333-0000000000c3",
        "timestamp": ts,
        "permissionMode": "default",
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "promptSource": "system",
        "sentAtMs": 1_796_779_037_717i64,
        "rowSource": "session",
        "turnOrigin": "task-notification",
        "turnPromptId": "promp_01",
        "turnPosition": {"promptIndex": 1, "turnIndex": 2},
        "queueSkipAttachments": true,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser",
        "dataFlowOn": true
    })
    .to_string()
}

/// The mid-turn-absorbed shape: a notification that reached the transcript only as an
/// `attachment` line's `queued_command` prompt, with no `user` line. `status: None` omits the
/// `<status>` line entirely.
fn attachment_notification_value(task_id: &str, status: Option<&str>) -> Value {
    let mut prompt = format!(
        "<task-notification>\n<task-id>{task_id}</task-id>\n\
         <tool-use-id>toolu_01</tool-use-id>\n<output-file>/tmp/out/{task_id}</output-file>\n"
    );
    if let Some(status) = status {
        prompt.push_str(&format!("<status>{status}</status>\n"));
    }
    prompt.push_str("<summary>Background task ended</summary>\n</task-notification>");
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a010",
        "isSidechain": false,
        "type": "attachment",
        "attachment": {
            "type": "queued_command",
            "prompt": prompt,
            "commandMode": "task-notification",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "rowSource": "recorded"
        },
        "uuid": "5bbbbbbb-1111-4222-8333-0000000000b5",
        "timestamp": TS,
        "sessionId": SESSION,
        "version": "2.1.341"
    })
}

fn attachment_notification_line(task_id: &str, status: Option<&str>) -> String {
    attachment_notification_value(task_id, status).to_string()
}

/// A `queue-operation` enqueue/remove carrying the same notification text: an enqueue alone is
/// not a delivery, and a remove only records the mid-turn absorption, so neither counts.
fn queue_operation_notification_line(operation: &str, task_id: &str, status: &str) -> String {
    let mut value = json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a011",
        "isSidechain": false,
        "type": "queue-operation",
        "operation": operation,
        "content": format!(
            "<task-notification>\n<task-id>{task_id}</task-id>\n<status>{status}</status>\n</task-notification>"
        ),
        "uuid": "6ccccccc-1111-4222-8333-0000000000c6",
        "timestamp": TS,
        "sessionId": SESSION
    });
    if operation == "remove" {
        value["reason"] = json!("absorbed_mid_turn");
    }
    value.to_string()
}

/// The `taskstop` shape.
fn taskstop_line(task_id: &str, ts: &str) -> String {
    let mut wire = Map::new();
    wire.insert(
        "call_bf620672c8bb4f019aeda64a".to_string(),
        json!({"task_id": task_id}),
    );
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a004",
        "isSidechain": false,
        "message": {
            "id": "msg_04",
            "type": "message",
            "role": "assistant",
            "model": "claude-fable-5-2",
            "content": [
                {
                    "type": "tool_use",
                    "id": "call_bf620672c8bb4f019aeda64a",
                    "name": "TaskStop",
                    "input": {"task_id": task_id}
                }
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 381,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 133120,
                "output_tokens": 32,
                "output_tokens_details": {"thinking_tokens": 0},
                "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                "service_tier": "standard",
                "cache_creation": {
                    "ephemeral_1h_input_tokens": 0,
                    "ephemeral_5m_input_tokens": 0
                },
                "inference_geo": "US",
                "iterations": [],
                "speed": 41.2,
                "fallback_credit": null
            },
            "stop_details": null
        },
        "toolInputStreamMs": 1,
        "wireToolInputs": Value::Object(wire),
        "apiBlockIndex": 0,
        "requestRef": "ref_04",
        "requestedModel": "claude-fable-5-2",
        "promptCacheRequested": "none",
        "type": "assistant",
        "uuid": "d4444444-1111-4222-8333-0000000000d4",
        "timestamp": ts,
        "effort": "high",
        "perTurnEffort": null,
        "madeBy": "claude-code",
        "userType": "external",
        "entrypoint": "cli",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser"
    })
    .to_string()
}

/// The `wakeup` (and `wakeup-stop`) shape. `delay` is a `Value` so the invalid forms (a float,
/// a negative integer) keep being JSON numbers.
fn wakeup_line(id: &str, delay: Value, reason: Option<&str>, stop: bool, ts: &str) -> String {
    let mut input = json!({"delaySeconds": delay, "prompt": "Continue the task", "noop": true});
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    if stop {
        input["stop"] = json!(true);
    }
    let mut wire = Map::new();
    wire.insert(id.to_string(), input.clone());
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a005",
        "isSidechain": false,
        "message": {
            "id": "msg_05",
            "type": "message",
            "role": "assistant",
            "model": "claude-fable-5-2",
            "content": [
                {
                    "type": "tool_use",
                    "id": id,
                    "name": "ScheduleWakeup",
                    "input": input
                }
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 546,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 87360,
                "output_tokens": 139,
                "output_tokens_details": {"thinking_tokens": 0},
                "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                "service_tier": "standard",
                "cache_creation": {
                    "ephemeral_1h_input_tokens": 0,
                    "ephemeral_5m_input_tokens": 0
                },
                "inference_geo": "US",
                "iterations": [],
                "speed": 26.8,
                "fallback_credit": null
            },
            "stop_details": null
        },
        "toolInputStreamMs": 690,
        "wireToolInputs": Value::Object(wire),
        "apiBlockIndex": 2,
        "requestRef": "ref_05",
        "requestedModel": "claude-fable-5-2",
        "promptCacheRequested": "none",
        "attributionSkill": "loop",
        "attributionPlugin": "loop",
        "type": "assistant",
        "uuid": "e5555555-1111-4222-8333-0000000000e5",
        "timestamp": ts,
        "effort": "high",
        "perTurnEffort": null,
        "madeBy": "claude-code",
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser"
    })
    .to_string()
}

/// The `ScheduleWakeup` tool's result line: a user `tool_result` for the tool_use id, on the
/// lean shape every tool result shares (no `backgroundTaskId`; the seed pairs by id alone).
fn wakeup_result_line(tool_use_id: &str, is_error: bool, ts: &str) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a006",
        "isSidechain": false,
        "promptId": "promp_05",
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {
                    "tool_use_id": tool_use_id,
                    "type": "tool_result",
                    "content": "Wakeup scheduled",
                    "is_error": is_error
                }
            ]
        },
        "uuid": "f6666666-1111-4222-8333-0000000000f6",
        "timestamp": ts,
        "toolUseResult": {"noop": true},
        "session_id": SESSION,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341",
        "gitBranch": "i19-t2-seed-parser",
        "dataFlowOn": true
    })
    .to_string()
}

/// The same notification text pasted by a human: a plain `user` line with string content, no
/// `origin`, no `promptSource`.
fn pasted_notification_line(task_id: &str, status: &str) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a007",
        "isSidechain": false,
        "type": "user",
        "message": {
            "role": "user",
            "content": format!(
                "<task-notification>\n<task-id>{task_id}</task-id>\n<status>{status}</status>\n</task-notification>"
            )
        },
        "uuid": "17777777-1111-4222-8333-000000000071",
        "timestamp": TS,
        "userType": "external",
        "entrypoint": "cli",
        "cwd": "/home/user/proj",
        "sessionId": SESSION,
        "version": "2.1.341"
    })
    .to_string()
}

/// A `queue-operation` line carrying a copy of the notification: another type, so it never
/// counts (§3.2).
fn queue_operation_line(task_id: &str, status: &str) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a008",
        "isSidechain": false,
        "type": "queue-operation",
        "queue": [
            {
                "type": "user",
                "origin": {"kind": "task-notification", "producer": "session-task"},
                "promptSource": "system",
                "message": {
                    "role": "user",
                    "content": format!(
                        "<task-notification>\n<task-id>{task_id}</task-id>\n<status>{status}</status>\n</task-notification>"
                    )
                },
                "uuid": "28888888-1111-4222-8333-000000000082",
                "timestamp": TS
            }
        ],
        "uuid": "39999999-1111-4222-8333-000000000093",
        "timestamp": TS,
        "sessionId": SESSION
    })
    .to_string()
}

/// An ordinary assistant text line, padded to `pad_to` bytes for the timing harness.
fn assistant_text_line(pad_to: usize, ts: &str) -> String {
    json!({
        "parentUuid": "d1e2f3a4-1111-4222-8333-00000000a009",
        "isSidechain": false,
        "message": {
            "role": "assistant",
            "model": "claude-fable-5-2",
            "content": [
                {"type": "text", "text": format!("Working on it. {}", "w".repeat(pad_to))}
            ]
        },
        "type": "assistant",
        "uuid": "4aaaaaaa-1111-4222-8333-0000000000a4",
        "timestamp": ts,
        "sessionId": SESSION
    })
    .to_string()
}

fn lines_str(lines: &[String]) -> impl Iterator<Item = &str> {
    lines.iter().map(|line| line.as_str())
}

fn open_task(id: &str) -> SeedItem {
    SeedItem {
        kind: ItemKind::Background,
        id: id.to_string(),
        text: format!("background {id}: earlier work"),
        fire_at_ns: None,
        output_path: Some(format!("/tmp/out/{id}.log")),
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Background tasks.
// ---------------------------------------------------------------------------------------------

#[test]
fn start_and_result_leave_the_task_open() {
    let lines = [
        bg_start_line(
            "toolu_01A",
            "cargo build --release",
            Some("build the crate"),
            TS,
        ),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.bg_starts.len(), 1);
    assert_eq!(window.lines_unparsed, 0);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 1);
    assert_eq!(
        counts,
        Counts {
            seeded: 1,
            dropped_secret: 0,
            text_truncated: 0,
            lines_unparsed: 0,
            lines_ambiguous: 0
        }
    );
    let item = &seed.items[0];
    assert_eq!(item.kind, ItemKind::Background);
    assert_eq!(item.id, "b0alpha");
    assert_eq!(item.text, "background b0alpha: build the crate");
    assert_eq!(item.output_path.as_deref(), Some("/tmp/out/b0alpha.log"));
    assert_eq!(item.fire_at_ns, None);
}

#[test]
fn notification_status_ends_the_task() {
    for status in ["completed", "failed", "killed", "stopped"] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            notification_line("b0alpha", Some(status), TS),
        ];
        let window = scan(lines_str(&lines), NOW);
        assert_eq!(
            window.bg_ends.get("b0alpha").map(String::as_str),
            Some(status),
            "{status}"
        );
        let (seed, counts) = apply(&Seed::default(), &window, NOW);
        assert!(seed.items.is_empty(), "{status}");
        assert_eq!(counts.seeded, 0, "{status}");
    }
}

#[test]
fn notification_without_a_known_status_ends_nothing() {
    for status in [None, Some("running")] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            notification_line("b0alpha", status, TS),
        ];
        let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
        assert_eq!(seed.items.len(), 1, "{status:?}");
        assert_eq!(counts.seeded, 1, "{status:?}");
    }
}

#[test]
fn attachment_notification_ends_the_task() {
    for status in ["completed", "failed", "killed", "stopped"] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            attachment_notification_line("b0alpha", Some(status)),
        ];
        let window = scan(lines_str(&lines), NOW);
        assert_eq!(
            window.bg_ends.get("b0alpha").map(String::as_str),
            Some(status),
            "{status}"
        );
        let (seed, counts) = apply(&Seed::default(), &window, NOW);
        assert!(seed.items.is_empty(), "{status}");
        assert_eq!(counts.seeded, 0, "{status}");
    }
}

#[test]
fn attachment_notification_missing_any_mark_ends_nothing() {
    let missing_type = {
        let mut value = attachment_notification_value("b0alpha", Some("completed"));
        value["attachment"].as_object_mut().unwrap().remove("type");
        value.to_string()
    };
    let missing_command_mode = {
        let mut value = attachment_notification_value("b0alpha", Some("completed"));
        value["attachment"]
            .as_object_mut()
            .unwrap()
            .remove("commandMode");
        value.to_string()
    };
    let missing_origin_kind = {
        let mut value = attachment_notification_value("b0alpha", Some("completed"));
        value["attachment"]["origin"]
            .as_object_mut()
            .unwrap()
            .remove("kind");
        value.to_string()
    };
    let missing_prompt_prefix = {
        let mut value = attachment_notification_value("b0alpha", Some("completed"));
        let prompt = value["attachment"]["prompt"].as_str().unwrap().to_string();
        value["attachment"]["prompt"] = json!(format!("pasted text\n{prompt}"));
        value.to_string()
    };
    let missing_outer_type = {
        let mut value = attachment_notification_value("b0alpha", Some("completed"));
        value.as_object_mut().unwrap().remove("type");
        value.to_string()
    };
    for (label, end_line) in [
        ("attachment.type", missing_type),
        ("commandMode", missing_command_mode),
        ("origin.kind", missing_origin_kind),
        ("prompt prefix", missing_prompt_prefix),
        ("line type", missing_outer_type),
    ] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            end_line,
        ];
        let window = scan(lines_str(&lines), NOW);
        assert!(!window.bg_ends.contains_key("b0alpha"), "{label}");
        let (seed, counts) = apply(&Seed::default(), &window, NOW);
        assert_eq!(seed.items.len(), 1, "{label}");
        assert_eq!(counts.seeded, 1, "{label}");
    }
}

#[test]
fn attachment_notification_without_a_known_status_ends_nothing() {
    for status in [None, Some("running")] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            attachment_notification_line("b0alpha", status),
        ];
        let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
        assert_eq!(seed.items.len(), 1, "{status:?}");
        assert_eq!(counts.seeded, 1, "{status:?}");
    }
}

#[test]
fn queue_operation_enqueue_or_remove_ends_nothing() {
    for operation in ["enqueue", "remove"] {
        let lines = [
            bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
            bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
            queue_operation_notification_line(operation, "b0alpha", "completed"),
        ];
        let window = scan(lines_str(&lines), NOW);
        assert!(!window.bg_ends.contains_key("b0alpha"), "{operation}");
        let (seed, counts) = apply(&Seed::default(), &window, NOW);
        assert_eq!(seed.items.len(), 1, "{operation}");
        assert_eq!(counts.seeded, 1, "{operation}");
    }
}

#[test]
fn the_same_text_pasted_by_a_human_is_ignored() {
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        pasted_notification_line("b0alpha", "completed"),
    ];
    let (seed, _) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert_eq!(seed.items.len(), 1);
}

#[test]
fn lines_of_other_types_never_count() {
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        queue_operation_line("b0alpha", "completed"),
        json!({"type": "api-request-blob", "blob": "deadbeef", "timestamp": TS}).to_string(),
        json!({"type": "attachment", "url": "file:///tmp/x", "timestamp": TS}).to_string(),
    ];
    let (seed, _) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert_eq!(seed.items.len(), 1);
}

#[test]
fn taskstop_ends_the_task() {
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        taskstop_line("b0alpha", TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    // A TaskStop records the `stopped` status (#21 §4.1), like a stopped notification.
    assert_eq!(
        window.bg_ends.get("b0alpha").map(String::as_str),
        Some("stopped")
    );
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
}

#[test]
fn the_first_end_recorded_for_a_task_wins() {
    // A TaskStop after the task already reported `completed` does not overwrite it.
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        notification_line("b0alpha", Some("completed"), TS),
        taskstop_line("b0alpha", TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(
        window.bg_ends.get("b0alpha").map(String::as_str),
        Some("completed"),
        "the notification's end was recorded first"
    );
    // And the other way round: a TaskStop first keeps `stopped` against a later
    // notification.
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        taskstop_line("b0alpha", TS),
        notification_line("b0alpha", Some("completed"), TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(
        window.bg_ends.get("b0alpha").map(String::as_str),
        Some("stopped")
    );
}

#[test]
fn bg_ends_keep_each_notifications_status() {
    // #21 §4.1: the map keeps the status a notification carried, per task.
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        bg_start_line("toolu_01B", "cargo test", Some("test"), TS),
        bg_result_line("toolu_01B", "b0beta", "/tmp/out/b0beta.log", false, TS),
        notification_line("b0alpha", Some("completed"), TS),
        notification_line("b0beta", Some("failed"), TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.bg_ends.len(), 2);
    assert_eq!(
        window.bg_ends.get("b0alpha").map(String::as_str),
        Some("completed")
    );
    assert_eq!(
        window.bg_ends.get("b0beta").map(String::as_str),
        Some("failed")
    );
}

#[test]
fn an_errored_result_never_opens_the_task() {
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", true, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
}

#[test]
fn a_missing_description_leaves_the_bare_form() {
    let lines = [
        bg_start_line("toolu_01B", "sleep 1000", None, TS),
        bg_result_line("toolu_01B", "b0bare", "/tmp/out/b0bare.log", false, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert_eq!(seed.items[0].text, "background b0bare");
    assert_eq!(counts.seeded, 1);
}

#[test]
fn a_start_without_its_result_line_opens_nothing() {
    // The result names the task; without it there is no id to seed (§3.2).
    let lines = [bg_start_line("toolu_01C", "cargo build", Some("build"), TS)];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
}

#[test]
fn a_prev_item_whose_start_is_outside_the_window_is_kept_until_its_end() {
    let prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![open_task("b0old"), open_task("b0keep")],
    };
    // No word of either task in the window: both carry.
    let quiet = [assistant_text_line(20, TS)];
    let (seed, _) = apply(&prev, &scan(lines_str(&quiet), NOW), NOW);
    assert_eq!(seed.items.len(), 2);
    // The end appears: only that task goes.
    let ended = [notification_line("b0old", Some("completed"), TS)];
    let (seed, _) = apply(&prev, &scan(lines_str(&ended), NOW), NOW);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].id, "b0keep");
}

#[test]
fn a_start_in_both_prev_and_window_appears_once() {
    let window1 = [
        bg_start_line("toolu_01A", "cargo build", Some("build a"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
    ];
    let (seed1, counts1) = apply(&Seed::default(), &scan(lines_str(&window1), NOW), NOW);
    assert_eq!(counts1.seeded, 1);
    // The next window still holds the same start (16 MiB reaches back over the compact) plus a
    // new one.
    let window2 = [
        bg_start_line("toolu_01A", "cargo build", Some("build a"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        bg_start_line("toolu_02B", "cargo test", Some("test b"), TS),
        bg_result_line("toolu_02B", "b0beta", "/tmp/out/b0beta.log", false, TS),
    ];
    let (seed2, counts2) = apply(&seed1, &scan(lines_str(&window2), NOW), NOW);
    assert_eq!(counts2.seeded, 1);
    assert_eq!(seed2.items.len(), 2);
    assert_eq!(seed2.items[0], seed1.items[0]);
    assert_eq!(seed2.items[1].id, "b0beta");
    // Folding the same window a third time changes nothing.
    let (seed3, counts3) = apply(&seed2, &scan(lines_str(&window2), NOW), NOW);
    assert_eq!(seed3, seed2);
    assert_eq!(counts3.seeded, 0);
}

#[test]
fn new_items_keep_transcript_order_not_task_id_order() {
    // The task ids sort opposite to the transcript: the start lines name b0alpha's tool_use
    // first, but the pairing result lines open b0zulu first (the order a start became open is
    // its result line's, not its start line's). t4 reads the newest seeded item -- the last --
    // as its recall query, so the seed must say which one that is.
    let lines = [
        bg_start_line("toolu_02B", "cargo test", Some("test b"), TS),
        bg_start_line("toolu_01A", "cargo build", Some("build a"), TS),
        bg_result_line("toolu_01A", "b0zulu", "/tmp/out/b0zulu.log", false, TS),
        bg_result_line("toolu_02B", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.bg_open_order, ["b0zulu", "b0alpha"]);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 2);
    let ids: Vec<&str> = seed.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["b0zulu", "b0alpha"]);
    // The newest is last, not first (a task-id sort would put b0alpha first).
    assert_eq!(seed.items.last().unwrap().id, "b0alpha");
}

#[test]
fn a_line_with_several_pending_background_results_opens_none_of_them() {
    // One user line answers both pending starts and a wake-up. The line-level `toolUseResult`
    // cannot say which result its `backgroundTaskId` names, so neither start opens and the line
    // is counted; the wake-up pairs by its own tool_use_id and still activates.
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build a"), TS),
        bg_start_line("toolu_02B", "cargo test", Some("test b"), TS),
        wakeup_line("call_w1", json!(1500), Some("check CI"), false, TS),
        multi_result_line(
            &[
                ("toolu_01A", false),
                ("toolu_02B", false),
                ("call_w1", false),
            ],
            "b0amb",
            TS,
        ),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert!(window.bg_starts.is_empty());
    assert_eq!(window.lines_ambiguous, 1);
    assert_eq!(window.wakeup.as_ref().unwrap().id, "call_w1");
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 1);
    assert_eq!(counts.lines_ambiguous, 1);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].kind, ItemKind::Wakeup);
}

#[test]
fn a_line_with_one_pending_background_result_still_pairs_alongside_another() {
    // toolu_X has no start in the window (an ordinary foreground result): the line holds exactly
    // one tool_result for a pending background start, so the line-level field still pairs it.
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build a"), TS),
        multi_result_line(&[("toolu_X", false), ("toolu_01A", false)], "b0one", TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.lines_ambiguous, 0);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 1);
    assert_eq!(counts.lines_ambiguous, 0);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].id, "b0one");
    assert_eq!(seed.items[0].text, "background b0one: build a");
}

// ---------------------------------------------------------------------------------------------
// Wake-ups.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_future_wakeup_is_open_and_a_past_one_is_gone() {
    let lines = [
        wakeup_line("call_w1", json!(1500), Some("check CI"), false, TS),
        wakeup_result_line("call_w1", false, TS),
    ];
    // Future at `NOW`: open.
    let window = scan(lines_str(&lines), NOW);
    let start = window.wakeup.as_ref().unwrap();
    assert_eq!(start.id, "call_w1");
    assert_eq!(start.fire_at_ns, FIRE_1500);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 1);
    let item = &seed.items[0];
    assert_eq!(item.kind, ItemKind::Wakeup);
    assert_eq!(item.id, "call_w1");
    assert_eq!(item.fire_at_ns, Some(FIRE_1500));
    assert!(item.output_path.is_none());
    // The text shape is local time plus the reason; only the shape is asserted here (the zone
    // is pinned in snap_seed_tz.rs).
    assert!(item.text.starts_with("wake-up at "), "{}", item.text);
    let hhmm = &item.text["wake-up at ".len().."wake-up at ".len() + 5];
    assert_eq!(hhmm.len(), 5, "{}", item.text);
    assert_eq!(hhmm.as_bytes()[2], b':');
    assert!(item.text.ends_with(": check CI"), "{}", item.text);
    // Past at the fire time: gone, from the window and from a carried prev.
    let later = FIRE_1500;
    let window2 = scan(lines_str(&lines), later);
    assert!(window2.wakeup.is_none());
    let (seed2, _) = apply(&Seed::default(), &window2, later);
    assert!(seed2.items.is_empty());
    let (seed3, counts3) = apply(&seed, &window, later);
    assert!(seed3.items.is_empty());
    assert_eq!(counts3.seeded, 0);
}

#[test]
fn a_wakeup_without_a_reason_leaves_the_bare_form() {
    let lines = [
        wakeup_line("call_w2", json!(60), None, false, TS),
        wakeup_result_line("call_w2", false, TS),
    ];
    let (seed, _) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    let text = &seed.items[0].text;
    assert!(text.starts_with("wake-up at "), "{text}");
    assert_eq!(text.len(), "wake-up at ".len() + 5, "{text}");
}

#[test]
fn a_later_wakeup_replaces_the_earlier() {
    let lines = [
        wakeup_line("call_w1", json!(60), Some("first reason"), false, TS),
        wakeup_result_line("call_w1", false, TS),
        wakeup_line("call_w2", json!(1500), Some("second reason"), false, TS),
        wakeup_result_line("call_w2", false, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.wakeup.as_ref().unwrap().id, "call_w2");
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(counts.seeded, 1);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].id, "call_w2");
    assert_eq!(seed.items[0].fire_at_ns, Some(FIRE_1500));
    assert!(seed.items[0].text.ends_with(": second reason"));
}

#[test]
fn stop_true_cancels_the_wakeup() {
    let lines = [
        wakeup_line("call_w1", json!(1500), Some("check CI"), false, TS),
        wakeup_result_line("call_w1", false, TS),
        wakeup_line("call_w9", json!(60), Some("stopping"), true, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert!(window.wakeup.is_none());
    assert!(window.wakeup_touched);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
    // A stop in the window also clears a wake-up the previous seed carried.
    let prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![SeedItem {
            kind: ItemKind::Wakeup,
            id: "call_w1".to_string(),
            text: "wake-up at 09:32: check CI".to_string(),
            fire_at_ns: Some(FIRE_1500),
            output_path: None,
            zoneout_output_bytes: None,
            zoneout_output_mtime_ns: None,
        }],
    };
    let stop_only = [wakeup_line(
        "call_w9",
        json!(60),
        Some("stopping"),
        true,
        TS,
    )];
    let (seed2, _) = apply(&prev, &scan(lines_str(&stop_only), NOW), NOW);
    assert!(seed2.items.is_empty());
}

#[test]
fn negative_and_float_delays_are_ignored() {
    let lines = [
        wakeup_line("call_ok", json!(1500), Some("good one"), false, TS),
        wakeup_result_line("call_ok", false, TS),
        wakeup_line("call_neg", json!(-60), Some("negative"), false, TS),
        wakeup_result_line("call_neg", false, TS),
        wakeup_line("call_flt", json!(1500.5), Some("float"), false, TS),
        wakeup_result_line("call_flt", false, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    let start = window.wakeup.as_ref().unwrap();
    assert_eq!(start.id, "call_ok");
    assert_eq!(start.fire_at_ns, FIRE_1500);
    // On their own, the ignored forms seed nothing.
    let lone = [
        wakeup_line("call_neg", json!(-60), Some("negative"), false, TS),
        wakeup_result_line("call_neg", false, TS),
        wakeup_line("call_flt", json!(1500.5), Some("float"), false, TS),
        wakeup_result_line("call_flt", false, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lone), NOW), NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
}

#[test]
fn an_errored_wakeup_result_is_ignored() {
    let lines = [
        wakeup_line("call_w1", json!(1500), Some("check CI"), false, TS),
        wakeup_result_line("call_w1", true, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert!(window.wakeup.is_none());
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.seeded, 0);
}

#[test]
fn fire_at_is_the_line_timestamp_plus_the_delay() {
    // Epoch-anchored, so the timestamp parser is pinned by arithmetic: 1970-01-02T00:00:30.5Z
    // is 86_430.5 s; +10 s is 86_440.5 s. The +08:00 offset form reads the same instant. `now`
    // is 0, before both fire times, so scan does not expire them.
    let z = [
        wakeup_line(
            "call_z",
            json!(10),
            Some("fraction"),
            false,
            "1970-01-02T00:00:30.5Z",
        ),
        wakeup_result_line("call_z", false, "1970-01-02T00:00:30.5Z"),
    ];
    let window = scan(lines_str(&z), 0);
    assert_eq!(
        window.wakeup.as_ref().unwrap().fire_at_ns,
        86_440_500_000_000
    );
    let offset = [
        wakeup_line(
            "call_o",
            json!(10),
            Some("offset"),
            false,
            "1970-01-01T08:00:30+08:00",
        ),
        wakeup_result_line("call_o", false, "1970-01-01T08:00:30+08:00"),
    ];
    let window = scan(lines_str(&offset), 0);
    assert_eq!(window.wakeup.as_ref().unwrap().fire_at_ns, 40_000_000_000);
}

#[test]
fn a_day_past_the_month_length_never_fires() {
    // A timestamp whose day is past the month's length is not a timestamp: such a start never
    // becomes pending. 2026-02-31 is the r2 ticket's example; 2026-02-29 is a non-leap February;
    // 2026-04-31 a 30-day month; 1900-02-29 a century not divisible by 400 (not a leap year).
    for bad in [
        "2026-02-31T00:00:00Z",
        "2026-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "1900-02-29T00:00:00Z",
    ] {
        let lines = [
            wakeup_line("call_bad", json!(10), Some("bad date"), false, bad),
            wakeup_result_line("call_bad", false, bad),
        ];
        let window = scan(lines_str(&lines), 0);
        assert!(window.wakeup.is_none(), "{bad}");
    }
    // Leap years land right: 2024 and 2000 take Feb 29 (2000 is divisible by 400), and 2026
    // stops at Feb 28. `now` is 0, before every fire time.
    for (good, midnight_secs) in [
        ("2024-02-29T00:00:00Z", 1_709_164_800i64),
        ("2000-02-29T00:00:00Z", 951_782_400),
        ("2026-02-28T00:00:00Z", 1_772_236_800),
    ] {
        let lines = [
            wakeup_line("call_good", json!(10), Some("good date"), false, good),
            wakeup_result_line("call_good", false, good),
        ];
        let window = scan(lines_str(&lines), 0);
        assert_eq!(
            window.wakeup.as_ref().unwrap().fire_at_ns,
            (midnight_secs + 10) * 1_000_000_000,
            "{good}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Text work: secret screen, control characters, truncation.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_secret_in_the_description_is_dropped_before_truncation() {
    // The token sits past byte 300 of the raw description, so a screen that ran on the
    // truncated text would never see it whole.
    let description = format!("{} ghp_Ab3dEf7GhI9jKl2Mn3pQr5StU8vWxYz1", "x".repeat(350));
    let lines = [
        bg_start_line("toolu_01S", "env", Some(&description), TS),
        bg_result_line("toolu_01S", "b0sec", "/tmp/out/b0sec.log", false, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert!(seed.items.is_empty());
    assert_eq!(counts.dropped_secret, 1);
    assert_eq!(counts.seeded, 0);
}

#[test]
fn control_characters_are_stripped() {
    let lines = [
        bg_start_line(
            "toolu_01T",
            "printf",
            Some("alpha\nbeta\tgamma\u{0}delta"),
            TS,
        ),
        bg_result_line("toolu_01T", "b0ctl", "/tmp/out/b0ctl.log", false, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert_eq!(seed.items[0].text, "background b0ctl: alphabetagammadelta");
    assert!(!seed.items[0].text.chars().any(char::is_control));
    assert_eq!(counts.text_truncated, 0);
}

#[test]
fn a_description_of_only_control_characters_takes_the_bare_form() {
    // Stripping runs before the empty check, so a description with nothing readable left --
    // here only control characters, none of them whitespace -- leaves the bare form, not
    // `background <id>: ` with an empty tail.
    let lines = [
        bg_start_line("toolu_01V", "printf", Some("\u{1}\u{7}\u{f}"), TS),
        bg_result_line(
            "toolu_01V",
            "b0onlyctl",
            "/tmp/out/b0onlyctl.log",
            false,
            TS,
        ),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    assert_eq!(seed.items[0].text, "background b0onlyctl");
    assert_eq!(counts.seeded, 1);
    assert_eq!(counts.dropped_secret, 0);
}

#[test]
fn a_long_cjk_description_truncates_at_a_utf8_boundary() {
    // "background b0cjk: " is 18 bytes, so 282 bytes of room: 93 three-byte 測 (279) plus the
    // three-byte ellipsis is exactly MAX_ITEM_TEXT.
    let lines = [
        bg_start_line("toolu_01U", "true", Some(&"測".repeat(200)), TS),
        bg_result_line("toolu_01U", "b0cjk", "/tmp/out/b0cjk.log", false, TS),
    ];
    let (seed, counts) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    let text = &seed.items[0].text;
    assert_eq!(text.len(), MAX_ITEM_TEXT);
    assert_eq!(text, &format!("background b0cjk: {}…", "測".repeat(93)));
    assert_eq!(counts.text_truncated, 1);
}

// ---------------------------------------------------------------------------------------------
// Seed forms and the cap.
// ---------------------------------------------------------------------------------------------

#[test]
fn the_db_form_carries_no_path_and_keeps_fire_at() {
    let lines = [
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
        wakeup_line("call_w1", json!(1500), Some("check CI"), false, TS),
        wakeup_result_line("call_w1", false, TS),
    ];
    let (seed, _) = apply(&Seed::default(), &scan(lines_str(&lines), NOW), NOW);
    let db = seed.to_db();
    let items = db.as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].get("kind").and_then(|v| v.as_str()),
        Some("background")
    );
    assert_eq!(items[0].get("id").and_then(|v| v.as_str()), Some("b0alpha"));
    assert!(items[0].get("output_path").is_none());
    assert!(items[0].get("fire_at_ns").is_none());
    assert_eq!(
        items[1].get("kind").and_then(|v| v.as_str()),
        Some("wakeup")
    );
    assert_eq!(
        items[1].get("fire_at_ns").and_then(|v| v.as_i64()),
        Some(FIRE_1500)
    );
    assert!(!db.to_string().contains("output_path"));
    assert!(!db.to_string().contains("/tmp/out"));
    // The local form keeps the path and round-trips.
    let raw = serde_json::to_string(&seed).unwrap();
    assert!(raw.contains("/tmp/out/b0alpha.log"));
    assert_eq!(serde_json::from_str::<Seed>(&raw).unwrap(), seed);
}

#[test]
fn cap_bytes_drops_the_oldest_items_until_it_fits() {
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: (0..90)
            .map(|index| SeedItem {
                kind: ItemKind::Background,
                id: format!("b0cap{index:03}"),
                text: "t".repeat(900),
                fire_at_ns: None,
                output_path: None,
                zoneout_output_bytes: None,
                zoneout_output_mtime_ns: None,
            })
            .collect(),
    };
    let before = serde_json::to_vec(&seed).unwrap().len();
    assert!(before > MAX_SEED_BYTES);
    let dropped = seed.cap_bytes(MAX_SEED_BYTES);
    assert!(dropped > 0);
    assert_eq!(seed.items.len(), 90 - dropped);
    assert!(serde_json::to_vec(&seed).unwrap().len() <= MAX_SEED_BYTES);
    // The oldest (front) went; the newest stayed.
    assert!(!seed.items.iter().any(|item| item.id == "b0cap000"));
    assert_eq!(seed.items.last().unwrap().id, "b0cap089");
    // Already fitting: nothing more goes.
    assert_eq!(seed.cap_bytes(MAX_SEED_BYTES), 0);
    assert_eq!(seed.items.len(), 90 - dropped);
}

#[test]
fn cap_bytes_subtraction_is_exact_at_the_boundary() {
    // The size arithmetic must reproduce the serializer's exactly, commas included. The bound is
    // set to the two-newest seed's serialized length, then to one byte less: exactly one item
    // goes at the first, two at the second. A comma mis-counted drifts the computed size one
    // byte per drop, and at an adjacent-boundary pair like this it can only land on the wrong
    // side -- one byte under drops an item too many, one byte over stops a drop too early.
    let item = |id: &str| SeedItem {
        kind: ItemKind::Background,
        id: id.to_string(),
        text: format!("t {id}"),
        fire_at_ns: None,
        output_path: None,
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    };
    let two_newest = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![item("b0x2"), item("b0x3")],
    };
    let fits_two = serde_json::to_vec(&two_newest).unwrap().len();
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![item("b0x1"), item("b0x2"), item("b0x3")],
    };
    assert_eq!(seed.cap_bytes(fits_two), 1);
    assert_eq!(seed.items, two_newest.items);
    assert_eq!(serde_json::to_vec(&seed).unwrap().len(), fits_two);
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![item("b0x1"), item("b0x2"), item("b0x3")],
    };
    assert_eq!(seed.cap_bytes(fits_two - 1), 2);
    assert_eq!(seed.items, vec![item("b0x3")]);
    assert!(serde_json::to_vec(&seed).unwrap().len() < fits_two);
}

// ---------------------------------------------------------------------------------------------
// The note (#21 §2.2): fields, the fold's keeping them, field-wise resolution, and the cap.
// ---------------------------------------------------------------------------------------------

fn sample_note(written_at_ns: i64) -> Note {
    Note {
        doing: Some("building the cap".into()),
        next: Some("run the gate".into()),
        promised: vec!["report back by five".into()],
        waiting: vec!["the review".into()],
        written_at_ns,
    }
}

#[test]
fn an_older_seed_file_still_reads_and_absent_fields_stay_absent() {
    // A file an older cort wrote: items only, an item with no zoneout baselines.
    let raw = r#"{"items":[{"kind":"background","id":"b1","text":"background b1: work"}]}"#;
    let seed: Seed = serde_json::from_str(raw).unwrap();
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].zoneout_output_bytes, None);
    assert_eq!(seed.items[0].zoneout_output_mtime_ns, None);
    assert_eq!(seed.note, None);
    assert_eq!(seed.zoned_out_at_ns, None);
    assert_eq!(seed.transcript_path, None);
    assert_eq!(seed.note_cleared_at_ns, None);
    // And the new fields serialize nowhere when absent, so the form is unchanged.
    assert_eq!(serde_json::to_string(&seed).unwrap(), raw);
    assert_eq!(
        serde_json::to_string(&Seed::default()).unwrap(),
        r#"{"items":[]}"#
    );
}

#[test]
fn note_texts_come_in_order_with_their_prefixes() {
    assert_eq!(
        sample_note(7).texts(),
        [
            "doing: building the cap",
            "next: run the gate",
            "promised: report back by five",
            "waiting: the review",
        ]
    );
    // An absent field contributes nothing; repeats keep their order.
    let note = Note {
        doing: None,
        next: None,
        promised: vec!["one".into(), "two".into()],
        waiting: vec!["three".into()],
        written_at_ns: 8,
    };
    assert_eq!(
        note.texts(),
        ["promised: one", "promised: two", "waiting: three"]
    );
    assert!(Note::default().texts().is_empty());
}

#[test]
fn apply_keeps_the_note_its_clear_stamp_and_the_capture_fields() {
    // A note plus the capture facts survive a fold that changes the items.
    let prev = Seed {
        items: vec![open_task("b0old")],
        note: Some(sample_note(42)),
        zoned_out_at_ns: Some(111),
        transcript_path: Some("/tmp/t.jsonl".into()),
        note_cleared_at_ns: None,
        project: None,
        ended: Vec::new(),
    };
    let (seed, _) = apply(&prev, &Window::default(), NOW);
    assert_eq!(seed.note, prev.note);
    assert_eq!(seed.zoned_out_at_ns, Some(111));
    assert_eq!(seed.transcript_path.as_deref(), Some("/tmp/t.jsonl"));
    assert_eq!(seed.note_cleared_at_ns, None);

    // A clear stamp survives too, and the database note stays hidden after it.
    let prev = Seed {
        items: vec![open_task("b0old")],
        note: None,
        zoned_out_at_ns: Some(111),
        transcript_path: Some("/tmp/t.jsonl".into()),
        note_cleared_at_ns: Some(222),
        project: None,
        ended: Vec::new(),
    };
    let (seed, _) = apply(&prev, &Window::default(), NOW);
    assert_eq!(seed.note, None);
    assert_eq!(seed.note_cleared_at_ns, Some(222));
    assert_eq!(resolve_note(Some(&seed), Some(&sample_note(9))), None);
}

#[test]
fn resolve_note_is_field_wise_never_file_wise() {
    let local_note = sample_note(1);
    let db_note = sample_note(2);
    // 1. The local note when present, even over a different database note.
    let local = Seed {
        note: Some(local_note.clone()),
        ..Seed::default()
    };
    assert_eq!(resolve_note(Some(&local), Some(&db_note)), Some(local_note));
    // 2. None when the local seed carries a clear stamp, database note notwithstanding.
    let local = Seed {
        note_cleared_at_ns: Some(5),
        project: None,
        ..Seed::default()
    };
    assert_eq!(resolve_note(Some(&local), Some(&db_note)), None);
    // 3. The database note when the local file merely lacks one (no stamp).
    let local = Seed::default();
    assert_eq!(
        resolve_note(Some(&local), Some(&db_note)),
        Some(db_note.clone())
    );
    // No local file at all resolves to the database note as well.
    assert_eq!(resolve_note(None, Some(&db_note)), Some(db_note));
    assert_eq!(resolve_note(None, None), None);
}

#[test]
fn cap_bytes_drops_items_never_the_note() {
    let note = sample_note(3);
    let item = |id: &str| SeedItem {
        kind: ItemKind::Background,
        id: id.to_string(),
        text: "t".repeat(900),
        fire_at_ns: None,
        output_path: None,
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    };
    let mut seed = Seed {
        items: (0..90)
            .map(|index| item(&format!("b0cap{index:03}")))
            .collect(),
        note: Some(note.clone()),
        ..Seed::default()
    };
    assert!(serde_json::to_vec(&seed).unwrap().len() > MAX_SEED_BYTES);
    let dropped = seed.cap_bytes(MAX_SEED_BYTES);
    assert!(dropped > 0);
    assert!(!seed.items.iter().any(|item| item.id == "b0cap000"));
    assert_eq!(seed.items.last().unwrap().id, "b0cap089");
    assert_eq!(seed.note, Some(note.clone()));
    assert!(serde_json::to_vec(&seed).unwrap().len() <= MAX_SEED_BYTES);

    // Even a bound the note alone exceeds drops only the items.
    let mut seed = Seed {
        items: vec![item("b0only")],
        note: Some(note.clone()),
        ..Seed::default()
    };
    assert_eq!(seed.cap_bytes(10), 1);
    assert!(seed.items.is_empty());
    assert_eq!(seed.note, Some(note));
}

#[test]
fn an_unparsable_line_is_skipped_and_counted() {
    let lines = [
        "{ not json".to_string(),
        bg_start_line("toolu_01A", "cargo build", Some("build"), TS),
        bg_result_line("toolu_01A", "b0alpha", "/tmp/out/b0alpha.log", false, TS),
    ];
    let window = scan(lines_str(&lines), NOW);
    assert_eq!(window.lines_unparsed, 1);
    let (seed, counts) = apply(&Seed::default(), &window, NOW);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(counts.lines_unparsed, 1);
}

// ---------------------------------------------------------------------------------------------
// Timing harness (ignored): the integrator runs it here and on macOS and records the readings
// in the spec's §3.5, against the 1500 ms transcript-read bound.
// ---------------------------------------------------------------------------------------------

fn generated_window(target_bytes: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut bytes = 0usize;
    let mut block = 0usize;
    while bytes < target_bytes {
        let tool_use = format!("toolu_gen{block:06}");
        let task = format!("b0gen{block:06}");
        let call = format!("call_gen{block:06}");
        for line in [
            bg_start_line(
                &tool_use,
                &format!("cargo build --release # {}", "x".repeat(600)),
                Some("build the crate"),
                TS,
            ),
            assistant_text_line(700, TS),
            bg_result_line(&tool_use, &task, &format!("/tmp/out/{task}.log"), false, TS),
            queue_operation_line(&task, "completed"),
            wakeup_line(&call, json!(1500), Some("check CI"), false, TS),
            wakeup_result_line(&call, false, TS),
        ] {
            bytes += line.len() + 1;
            lines.push(line);
        }
        block += 1;
    }
    lines
}

#[test]
#[ignore = "timing harness: run with --ignored --nocapture; the integrator records the ms in the spec's §3.5"]
fn scan_and_apply_over_4_and_16_mib() {
    for target in [4usize, 16] {
        let lines = generated_window(target * 1024 * 1024);
        let bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
        let scan_start = std::time::Instant::now();
        let window = scan(lines_str(&lines), NOW);
        let scan_elapsed = scan_start.elapsed();
        let apply_start = std::time::Instant::now();
        let (seed, counts) = apply(&Seed::default(), &window, NOW);
        let apply_elapsed = apply_start.elapsed();
        println!(
            "{target} MiB window: {bytes} bytes, {} lines, {} open items, {} seeded, {} unparsed; scan {} ms, apply {} ms",
            lines.len(),
            seed.items.len(),
            counts.seeded,
            counts.lines_unparsed,
            scan_elapsed.as_millis(),
            apply_elapsed.as_millis()
        );
    }
}

/// The remembered ended ids are bounded, keep the newest, and yield to a task the window shows
/// running again (#43).
#[test]
fn remembered_ends_are_bounded_and_yield_to_a_running_task() {
    let prev = Seed {
        ended: (0..cort::snap_seed::MAX_ENDED)
            .map(|n| format!("old{n}"))
            .collect(),
        ..Seed::default()
    };
    let mut window = Window::default();
    window.bg_ends.insert("new".into(), "completed".into());
    window.bg_ended.push("new".into());
    let (seed, _) = apply(&prev, &window, 0);
    assert_eq!(seed.ended.len(), cort::snap_seed::MAX_ENDED);
    assert_eq!(seed.ended.first().map(String::as_str), Some("old1"));
    assert_eq!(seed.ended.last().map(String::as_str), Some("new"));
    let mut again = Window::default();
    again.bg_starts.insert("new".into(), Default::default());
    again.bg_open_order.push("new".into());
    let (seed, _) = apply(&seed, &again, 0);
    assert!(!seed.ended.contains(&"new".to_string()));
    assert_eq!(seed.items.len(), 1);
}

/// Only a stop that was answered without an error is remembered: a refused one leaves the
/// task running.
#[test]
fn a_refused_stop_is_not_remembered_as_an_end() {
    for (is_error, remembered) in [(true, 0), (false, 1)] {
        let ask = json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_1", "name": "TaskStop", "input": {"task_id": "b0alpha"}}]}});
        let answer = json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "is_error": is_error, "content": "x"}]}});
        let lines = [ask.to_string(), answer.to_string()];
        let window = scan(lines.iter().map(String::as_str), 0);
        let (seed, _) = apply(&Seed::default(), &window, 0);
        assert_eq!(seed.ended.len(), remembered, "is_error: {is_error}");
    }
}

/// A full file drops the remembered ends before any open work.
#[test]
fn the_byte_cap_drops_remembered_ends_before_open_work() {
    let mut window = Window::default();
    window
        .bg_starts
        .insert("b0alpha".into(), Default::default());
    window.bg_open_order.push("b0alpha".into());
    window.bg_ended.push("b0done".into());
    let (mut seed, _) = apply(&Seed::default(), &window, 0);
    let full = serde_json::to_vec(&seed).unwrap().len();
    assert_eq!(seed.cap_bytes(full - 1), 0);
    assert_eq!((seed.items.len(), seed.ended.len()), (1, 0));
}
