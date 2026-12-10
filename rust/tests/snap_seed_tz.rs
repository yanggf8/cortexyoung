//! The wake-up item text reads this machine's local zone for its `HH:MM`. The zone is
//! process-wide, so this is the only test in its binary: it sets `TZ` before anything reads a
//! local time, the same pattern as `handoff_tz.rs`. The fixtures are the `wakeup` shapes of
//! ticket i19-t2, duplicated from `snap_seed.rs` because each test binary stands alone.

use cort::snap_seed::{apply, scan, Seed};
use serde_json::{json, Map, Value};

const SESSION: &str = "b18f0c2d-1111-4222-8333-000000000001";

fn wakeup_line(id: &str, delay: Value, reason: Option<&str>, ts: &str) -> String {
    let mut input = json!({"delaySeconds": delay, "prompt": "Continue the task", "noop": true});
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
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
                {"type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": input}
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

/// 2026-12-10T09:07:00Z + 1500 s fires at 09:32Z = 17:32 in Asia/Taipei (+08:00, no DST). The
/// zone is pinned to a non-UTC one so a runner already in UTC cannot pass by ignoring `TZ`.
#[test]
fn wakeup_text_uses_the_local_zone() {
    if !std::path::Path::new("/usr/share/zoneinfo/Asia/Taipei").exists() {
        eprintln!("SKIP: no tz database on this machine");
        return;
    }
    std::env::set_var("TZ", "Asia/Taipei");
    let lines = [
        wakeup_line(
            "call_tz1",
            json!(1500),
            Some("check CI"),
            "2026-12-10T09:07:00Z",
        ),
        wakeup_result_line("call_tz1", false, "2026-12-10T09:07:00Z"),
    ];
    let fire = 1_796_895_120i64 * 1_000_000_000;
    let window = scan(lines.iter().map(|line| line.as_str()), fire - 1);
    let (seed, counts) = apply(&Seed::default(), &window, fire - 1);
    assert_eq!(counts.seeded, 1);
    assert_eq!(seed.items.len(), 1);
    assert_eq!(seed.items[0].text, "wake-up at 17:32: check CI");
}
