//! D-35..D-41 — the Rust port kept the case ids (audit F-12).
//! Read/recall lean shapes follow proposal §1 and §3 (supersede JS D-41).

use cort::errors::CortError;
use cort::render::{parse_format, render, render_error, ErrorOutput, Format};
use serde_json::{json, Value};

/// D-35
#[test]
fn parse_format_accepts_json_and_lean_case_insensitively_and_rejects_anything_else() {
    assert_eq!(parse_format(None), Some(Format::Json));
    assert_eq!(parse_format(Some("json")), Some(Format::Json));
    assert_eq!(parse_format(Some("lean")), Some(Format::Lean));
    assert_eq!(parse_format(Some("LEAN")), Some(Format::Lean));
    assert_eq!(parse_format(Some("yaml")), None);
}

/// D-40
#[test]
fn unknown_commands_and_json_format_fall_through_to_the_json_contract() {
    let payload = json!({ "ok": true });
    assert_eq!(
        render(Some("usage"), Format::Lean, &payload),
        format!("{}\n", serde_json::to_string_pretty(&payload).unwrap())
    );
    assert_eq!(
        render(Some("internal-manifest-keys"), Format::Json, &payload),
        format!("{}\n", serde_json::to_string_pretty(&payload).unwrap())
    );
}

/// Error envelope to_json field names (spec §4.1). Since issue #12 the two formats differ by
/// stream: JSON prints the pretty envelope on stdout and the same `error:` line lean prints on
/// stderr, so a `| tail -1` caller can no longer read a failure as success. (Intended contract
/// change: this test used to assert lean == json.)
#[test]
fn error_envelope_to_json_uses_error_not_code() {
    let err = CortError::new("unknown_format", json!({ "hint": "--format json|lean" }));
    let out = match render_error(Format::Json, &err) {
        ErrorOutput::Both { stdout, stderr } => {
            assert_eq!(stderr, "error: unknown_format hint='--format json|lean'\n");
            stdout
        }
        other => panic!("a json error prints to both streams, got {other:?}"),
    };
    let parsed: Value = serde_json::from_str(out.trim_end()).unwrap();
    assert_eq!(parsed, err.to_json());
    assert!(parsed.get("code").is_none());
    assert_eq!(parsed["error"], "unknown_format");
    match render_error(Format::Lean, &err) {
        // Round 2: with no message, the scalar detail rides along, so the line still says
        // what to do; a value with whitespace is quoted.
        ErrorOutput::Stderr(line) => {
            assert_eq!(line, "error: unknown_format hint='--format json|lean'\n")
        }
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
}

/// Round 2: when a detail carries no message at all, the lean line keeps its scalar fields as
/// `key=value` -- strings, numbers and bools in key order, `known` joined with `|` -- so a
/// one-line consumer still sees which command, bound or candidate the refusal names.
#[test]
fn lean_error_without_message_lists_its_detail_fields() {
    let err = CortError::new(
        "unknown_command",
        json!({ "command": "nope", "known": ["add", "list", "remind"] }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: unknown_command command=nope known=add|list|remind\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
    let err = CortError::new(
        "invalid_usage_days",
        json!({ "provided": "99", "allowed": "1..=90", "strict": false, "count": 3 }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: invalid_usage_days allowed=1..=90 count=3 provided=99 strict=false\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
    // A map and a list that is not `known` are skipped, not rendered.
    let err = CortError::new(
        "x",
        json!({ "hint": "cort memory use <id8>", "rows": [1, 2], "deep": {"a": 1} }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => {
            assert_eq!(line, "error: x hint='cort memory use <id8>'\n")
        }
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
}

/// Round 2: the line never exceeds 300 characters, and clap's did-you-mean ends it.
#[test]
fn lean_error_line_is_capped_and_carries_the_suggestion() {
    let long: Vec<String> = (0..80).map(|i| format!("verb{i:02}")).collect();
    let err = CortError::new("unknown_command", json!({ "command": "x", "known": long }));
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => {
            assert_eq!(line.chars().count(), 301, "300 chars plus newline: {line}");
            assert!(line.starts_with("error: unknown_command command=x known=verb00|verb01"));
        }
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
    let err = CortError::new(
        "invalid_argument",
        json!({
            "command": "remind close",
            "argument": "--reson",
            "message": "error: unexpected argument '--reson' found\n  tip: a similar argument exists: '--reason'",
            "suggest": "--reason",
        }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: invalid_argument --reson: unexpected argument '--reson' found (did you mean '--reason'?)\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
}

/// The issue #12 line: an `invalid_argument` whose detail carries the argument, the expected
/// values and the refused value prints `error: invalid_argument --reason: expected a|b (got 'v')`
/// -- one line, the whole diagnosis, no JSON envelope.
#[test]
fn lean_error_names_the_argument_and_expected_values() {
    let err = CortError::new(
        "invalid_argument",
        json!({
            "command": "remind close",
            "argument": "--reason",
            "expected": ["done", "moot", "duplicate", "superseded"],
            "value": "done: verified ...",
            "message": "error: invalid value 'done: verified ...' for '--reason <REASON>'\n  [possible values: done, moot, duplicate, superseded]\n\nUsage: ...\n\nFor more information, try '--help'.",
        }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: invalid_argument --reason: expected done|moot|duplicate|superseded (got 'done: verified ...')\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
}

/// Without clap's structured values the line falls back to the first line of `detail.message`,
/// and a message with newlines still renders as exactly one line.
#[test]
fn lean_error_falls_back_to_the_first_message_line() {
    let err = CortError::new(
        "memory_error",
        json!({ "message": "remind_of_required: --reason duplicate needs --of <id>\nsecond line" }),
    );
    match render_error(Format::Lean, &err) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: memory_error remind_of_required: --reason duplicate needs --of <id>\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
    let bare = CortError::with_code("remote_timeout");
    match render_error(Format::Lean, &bare) {
        ErrorOutput::Stderr(line) => assert_eq!(line, "error: remote_timeout\n"),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
    // An argument without expected values keeps clap's message.
    let unknown_flag = CortError::new(
        "invalid_argument",
        json!({
            "command": "memory recall",
            "argument": "--format",
            "message": "error: unexpected argument '--format' found",
        }),
    );
    match render_error(Format::Lean, &unknown_flag) {
        ErrorOutput::Stderr(line) => assert_eq!(
            line,
            "error: invalid_argument --format: unexpected argument '--format' found\n"
        ),
        other => panic!("a lean error prints one line to stderr, got {other:?}"),
    }
}

/// serde_json's default map is alphabetical: cort's JSON key order contract IS
/// alphabetical, and every golden in this suite is written that way.
#[test]
fn json_pretty_print_uses_two_space_indent_and_trailing_newline() {
    let payload = json!({ "ok": true, "n": 1 });
    let out = render(None, Format::Json, &payload);
    assert_eq!(out, "{\n  \"n\": 1,\n  \"ok\": true\n}\n");
}
