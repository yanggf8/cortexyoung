//! JSON / lean rendering.

use crate::errors::CortError;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Lean,
}

/// JS `parseFormat`: non-string → `'json'`; `'LEAN'` → `'lean'`; unknown → `null`.
pub fn parse_format(raw: Option<&str>) -> Option<Format> {
    let value = match raw {
        Some(s) => s.to_ascii_lowercase(),
        None => "json".to_string(),
    };
    match value.as_str() {
        "lean" => Some(Format::Lean),
        "json" => Some(Format::Json),
        _ => None,
    }
}

fn pretty(payload: &Value) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(payload).unwrap_or_else(|_| "null".into())
    )
}

fn render_internal_manifest_keys(payload: &Value) -> String {
    let mut lines = Vec::new();
    for key in ["known", "legacy"] {
        if let Some(keys) = payload.get(key).and_then(Value::as_array) {
            for k in keys {
                if let Some(k) = k.as_str() {
                    lines.push(format!("{key}\t{k}"));
                }
            }
        }
    }
    format!("{}\n", lines.join("\n"))
}

pub fn render(command: Option<&str>, format: Format, payload: &Value) -> String {
    if format != Format::Lean {
        return pretty(payload);
    }
    match command {
        Some("internal-manifest-keys") => render_internal_manifest_keys(payload),
        _ => pretty(payload),
    }
}

/// Where a rendered error goes. Either way **stderr** gets exactly one `error: <code> ...` line.
/// A lean error is that line alone, nothing on stdout (issue #12). A JSON error is the pretty
/// envelope on stdout as it always was, and the line after it: `2>&1 | tail -1` showed only the
/// envelope's last `}`, and agents pipe most writes that way, so a refusal read as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorOutput {
    Both { stdout: String, stderr: String },
    Stderr(String),
}

/// Exit code 1 in both formats.
pub fn render_error(format: Format, err: &CortError) -> ErrorOutput {
    // The 300-character cap counts the whole line, `error: ` prefix included; capping
    // only the part after it shipped 308-character lines.
    let line: String = format!("error: {}", error_line(err))
        .chars()
        .take(300)
        .collect();
    let stderr = format!("{line}\n");
    match format {
        Format::Json => ErrorOutput::Both {
            stdout: pretty(&err.to_json()),
            stderr,
        },
        Format::Lean => ErrorOutput::Stderr(stderr),
    }
}

/// The one line a lean error carries: the code, then the shortest useful message. An
/// `invalid_argument` whose detail clap filled in names the argument and the values it wanted,
/// `invalid_argument --reason: expected done|moot|duplicate|superseded (got 'bogus')`; every
/// other error falls back to the first line of `detail.message`, or -- when there is no
/// message at all -- to the scalar detail fields as `key=value`, so a lean caller still sees
/// which command, candidate or bound a refusal names (`unknown_command command=nope
/// known=a|b|c`). Strings, numbers and bools print as they are (a value with whitespace is
/// quoted); `known`, a list of strings, joins with `|`; maps and other arrays are skipped, and
/// so are the keys already spoken for (`message`, `argument`, `expected`, `value`,
/// `suggest`). A clap did-you-mean ends the line as ` (did you mean '--reason'?)`. Whatever
/// the message carried, the line is flattened (no newlines) and capped at 300 characters.
fn error_line(err: &CortError) -> String {
    let detail = &err.detail;
    let message = || {
        detail
            .get("message")
            .and_then(Value::as_str)
            .map(|m| {
                m.lines()
                    .next()
                    .unwrap_or("")
                    .trim_start_matches("error: ")
                    .trim()
            })
            .filter(|m| !m.is_empty())
    };
    let argument = detail.get("argument").and_then(Value::as_str);
    let expected = detail
        .get("expected")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("|")
        })
        .filter(|joined| !joined.is_empty());
    let value = detail.get("value").and_then(Value::as_str);
    let mut line = match (argument, expected.as_deref(), value) {
        (Some(argument), Some(expected), Some(value)) => {
            format!(
                "{} {argument}: expected {expected} (got '{value}')",
                err.code
            )
        }
        // A `remind_too_long` message already opens with its argument
        // (`--text is 700 characters; ...`), so the generic `argument:` prefix
        // would print it twice.
        _ if err.code == "remind_too_long" && message().is_some() => {
            format!("{} {}", err.code, message().unwrap())
        }
        (Some(argument), _, _) if message().is_some() => {
            format!("{} {argument}: {}", err.code, message().unwrap())
        }
        (_, _, _) if message().is_some() => format!("{} {}", err.code, message().unwrap()),
        _ => err.code.clone(),
    };
    if message().is_none() {
        for (key, field) in detail.as_object().into_iter().flatten() {
            if matches!(
                key.as_str(),
                "message" | "argument" | "expected" | "value" | "suggest"
            ) {
                continue;
            }
            let spoken = match field {
                Value::String(s) => {
                    if s.contains(char::is_whitespace) {
                        format!("'{s}'")
                    } else {
                        s.clone()
                    }
                }
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Array(values) if key == "known" && values.iter().all(Value::is_string) => {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("|")
                }
                _ => continue,
            };
            line.push_str(&format!(" {key}={spoken}"));
        }
    }
    if let Some(suggest) = detail.get("suggest").and_then(Value::as_str) {
        line.push_str(&format!(" (did you mean '{suggest}'?)"));
    }
    // A structured hint rides along in the same `hint='<text>'` shape the scalar
    // fallback above prints for a message-less error, so a lean caller sees it on a
    // message-carrying one too (issue #14: `hint='free text goes in --note'`).
    if message().is_some() {
        if let Some(hint) = detail.get("hint").and_then(Value::as_str) {
            line.push_str(&format!(" hint='{hint}'"));
        }
    }
    line.replace(['\n', '\r', '\t'], " ")
}
