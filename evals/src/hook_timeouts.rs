//! How often do Claude Code hooks run into their time limit?
//!
//! Two sources, neither complete alone. The transcripts hold what the harness saw: a
//! `hook_success` or `hook_cancelled` attachment per hook run, the second with `timedOut`. A
//! killed `cort hook-remind` also leaves a trace its next run turns into an `unfinished` row in
//! `usage.db`, naming the phase it was stuck in. Both are read only.
//!
//! A resumed session copies lines, so a success is counted once by its `uuid` and a cancellation
//! once by its time, event, command, duration and directory. That is the algorithm behind the
//! 2026-12-24 and 2026-12-26 readings of NUC11i5, kept so later readings can be set beside them.

use crate::time;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// A success at or above this is counted in `over_2s`: near enough to the 5 s limit to watch.
const SLOW_MS: u64 = 2_000;
const NAME_CHARS: usize = 60;

/// Every transcript under `dir`, subagents' included. Symlinks are not followed.
fn transcripts(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_dir() {
            transcripts(&path, out)?;
        } else if kind.is_file() && path.extension().is_some_and(|x| x == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}

/// The command without its directory and flags: `cort hook-suggest`, `land-remind.sh`. A run the
/// harness recorded only by position (`command hook 1`) keeps that text: which hook it was is
/// a reading of the settings order, not something the record says.
fn hook_name(command: &str) -> String {
    if command.is_empty() {
        return "(no command)".into();
    }
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or_default().trim_matches('"');
    let program = program.rsplit('/').next().unwrap_or(program);
    let rest = words.take_while(|w| !w.starts_with('-'));
    let name: Vec<&str> = std::iter::once(program).chain(rest).collect();
    name.join(" ").chars().take(NAME_CHARS).collect()
}

#[derive(Default)]
struct Hook {
    successes: u64,
    over_2s: u64,
    max_ms: u64,
    timeouts: u64,
    cancelled_other: u64,
}

fn read_transcripts(dir: &Path, since: i64, until: i64) -> Result<Value, String> {
    let mut paths = Vec::new();
    transcripts(dir, &mut paths)?;
    let mut hooks: BTreeMap<String, Hook> = BTreeMap::new();
    let mut seen_success: HashSet<String> = HashSet::new();
    let mut seen_cancel: HashSet<String> = HashSet::new();
    let mut timeouts: Vec<(i64, Value)> = Vec::new();
    let mut undated = 0u64;
    for path in &paths {
        let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for line in BufReader::new(file).split(b'\n') {
            let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
            let line = String::from_utf8_lossy(&line);
            if !line.contains("hook_success") && !line.contains("hook_cancelled") {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let hook = &row["attachment"];
            let cancelled = match hook["type"].as_str() {
                Some("hook_success") => false,
                Some("hook_cancelled") => true,
                _ => continue,
            };
            let raw_at = row["timestamp"].as_str().unwrap_or("");
            let Ok(at) = time::parse_since(raw_at) else {
                undated += 1;
                continue;
            };
            if at < since || at >= until {
                continue;
            }
            let event = hook["hookEvent"].as_str().unwrap_or("?");
            let command = hook["command"].as_str().unwrap_or("");
            let ms = hook["durationMs"].as_u64().unwrap_or(0);
            let name = hook_name(command);
            let entry = hooks.entry(format!("{event} {name}")).or_default();
            if !cancelled {
                if seen_success.insert(row["uuid"].as_str().unwrap_or(&line).to_string()) {
                    entry.successes += 1;
                    entry.over_2s += u64::from(ms >= SLOW_MS);
                    entry.max_ms = entry.max_ms.max(ms);
                }
                continue;
            }
            let second = raw_at.get(..19).unwrap_or(raw_at);
            let same = format!("{second}\t{event}\t{command}\t{ms}\t{}", row["cwd"]);
            if !seen_cancel.insert(same) {
                continue;
            }
            if hook["timedOut"] == true {
                entry.timeouts += 1;
                timeouts.push((
                    at,
                    json!({"at": time::format_utc(at), "event": event, "hook": name, "ms": ms}),
                ));
            } else {
                entry.cancelled_other += 1;
            }
        }
    }
    timeouts.sort_by_key(|(at, _)| *at);
    let hooks: Map<String, Value> = hooks
        .into_iter()
        .map(|(name, h)| {
            let row = json!({
                "successes": h.successes,
                "over_2s": h.over_2s,
                "max_success_ms": h.max_ms,
                "timeouts": h.timeouts,
                "cancelled_other": h.cancelled_other,
            });
            (name, row)
        })
        .collect();
    Ok(json!({
        "files_read": paths.len(),
        "undated_skipped": undated,
        "hooks": hooks,
        "timeouts": timeouts.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
    }))
}

/// `cort hook-remind`'s own rows: how each run ended, and the unfinished and slow ones in full.
/// Every harness's rows count, unlike the transcripts, which are Claude Code's alone.
fn read_usage(db: &Path, since: i64, until: i64) -> Result<Value, String> {
    if !db.exists() {
        return Ok(json!({"status": "absent"}));
    }
    let fail = |e: rusqlite::Error| format!("{}: {e}", db.display());
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(fail)?;
    let mut stmt = conn
        .prepare(
            "SELECT ts, args_summary FROM command_log \
             WHERE command = 'hook-remind' AND ts >= ?1 AND ts < ?2 ORDER BY ts",
        )
        .map_err(fail)?;
    let rows = stmt
        .query_map([since, until], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .map_err(fail)?;
    let mut total = 0u64;
    let mut outcomes: BTreeMap<String, u64> = BTreeMap::new();
    let mut unfinished = Vec::new();
    let mut slow = Vec::new();
    for row in rows {
        let (ts, summary) = row.map_err(fail)?;
        let summary: Value = summary
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(Value::Null);
        let outcome = summary["hook"].as_str().unwrap_or("unreadable");
        total += 1;
        *outcomes.entry(outcome.to_string()).or_default() += 1;
        let detail = |fields: &[&str]| {
            let mut out = Map::new();
            out.insert("at".into(), json!(time::format_utc(ts)));
            for field in fields {
                if let Some(value) = summary.get(*field).filter(|v| !v.is_null()) {
                    out.insert((*field).into(), value.clone());
                }
            }
            Value::Object(out)
        };
        if outcome == "unfinished" {
            unfinished.push(detail(&[
                "harness",
                "phase",
                "phase_at_ms",
                "before_main_ms",
                "io_full_avg10",
            ]));
        } else if summary.get("slow_phase").is_some() {
            slow.push(detail(&[
                "harness",
                "slow_phase",
                "slow_phase_ms",
                "before_main_ms",
                "elapsed_ms",
                "io_full_avg10",
            ]));
        }
    }
    Ok(json!({
        "status": "read",
        "rows": total,
        "outcomes": outcomes,
        "unfinished": unfinished,
        "slow": slow,
    }))
}

/// The report over `[since, until)`, both RFC 3339 with an offset; `until` defaults to `now_ms`.
pub fn scan(
    dir: &Path,
    usage_db: &Path,
    since: &str,
    until: Option<&str>,
    now_ms: i64,
) -> Result<Value, String> {
    let since = time::parse_since(since)?;
    let until = match until {
        Some(raw) => time::parse_since(raw).map_err(|e| e.replacen("--since", "--until", 1))?,
        None => now_ms,
    };
    if since >= until {
        return Err("--since must be before --until".into());
    }
    Ok(json!({
        "report": "hook-timeouts",
        "window": {"since": time::format_utc(since), "until": time::format_utc(until)},
        "transcripts": read_transcripts(dir, since, until)?,
        "hook_remind_usage": read_usage(usage_db, since, until)?,
        "reading": "transcripts cover Claude Code only, and only files not yet deleted by its retention; a killed run is in the usage rows only once a later hook-remind picked up its trace; `command hook N` is a run the harness did not name",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINCE: &str = "2026-12-24T00:00:00Z";
    const UNTIL: &str = "2026-12-26T00:00:00Z";

    fn line(uuid: &str, at: &str, attachment: Value) -> String {
        json!({"type":"attachment","uuid":uuid,"timestamp":at,"cwd":"/p","attachment":attachment})
            .to_string()
    }
    fn success(command: &str, ms: u64) -> Value {
        json!({"type":"hook_success","hookEvent":"PreToolUse","command":command,"durationMs":ms})
    }
    fn cancelled(command: &str, ms: u64, timed_out: bool) -> Value {
        json!({"type":"hook_cancelled","hookEvent":"PreToolUse","command":command,
               "durationMs":ms,"timedOut":timed_out})
    }

    #[test]
    fn names_drop_the_directory_and_the_flags() {
        assert_eq!(
            hook_name("/home/x/.cargo/bin/cort hook-suggest --harness claude-code"),
            "cort hook-suggest"
        );
        assert_eq!(
            hook_name("$HOME/.claude/hooks/land-remind.sh"),
            "land-remind.sh"
        );
        assert_eq!(hook_name("command hook 1"), "command hook 1");
        assert_eq!(hook_name(""), "(no command)");
        assert_eq!(hook_name(&"字".repeat(200)).chars().count(), NAME_CHARS);
    }

    #[test]
    fn counts_each_run_once_inside_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("proj/session/subagents");
        fs::create_dir_all(&sub).unwrap();
        let suggest = "/bin/cort hook-suggest --harness claude-code";
        let in_window = "2026-12-24T01:00:00.123Z";
        let kept = [
            line("a", in_window, success(suggest, 40)),
            line("b", in_window, success(suggest, 2_500)),
            line("c", in_window, cancelled(suggest, 5_012, true)),
            line("d", "2026-12-24T03:00:00Z", cancelled(suggest, 90, false)),
            line(
                "e",
                "2026-12-24T02:00:00Z",
                cancelled("command hook 1", 5_001, true),
            ),
            line("f", "2026-12-23T23:59:59Z", success(suggest, 1)),
            line("g", "2026-12-26T00:00:00Z", cancelled(suggest, 5_000, true)),
            line("h", "", success(suggest, 1)),
            json!({"type":"user","message":{"content":"quotes hook_success and hook_cancelled"}})
                .to_string(),
            "hook_success, not JSON".into(),
        ];
        fs::write(tmp.path().join("proj/s1.jsonl"), kept.join("\n")).unwrap();
        // A resumed session copies the success as it is and the cancellation under a new uuid.
        let copies = [
            line("a", in_window, success(suggest, 40)),
            line("c2", in_window, cancelled(suggest, 5_012, true)),
            line("i", in_window, success(suggest, 10)),
        ];
        fs::write(sub.join("s2.jsonl"), copies.join("\n")).unwrap();
        let report = scan(
            tmp.path(),
            &tmp.path().join("none.db"),
            SINCE,
            Some(UNTIL),
            0,
        )
        .unwrap();
        let t = &report["transcripts"];
        assert_eq!(t["files_read"], 2);
        assert_eq!(t["undated_skipped"], 1);
        assert_eq!(
            t["hooks"],
            json!({
                "PreToolUse command hook 1": {"successes":0,"over_2s":0,"max_success_ms":0,"timeouts":1,"cancelled_other":0},
                "PreToolUse cort hook-suggest": {"successes":3,"over_2s":1,"max_success_ms":2500,"timeouts":1,"cancelled_other":1},
            })
        );
        let listed: Vec<&str> = t["timeouts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["hook"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["cort hook-suggest", "command hook 1"]);
        assert_eq!(report["hook_remind_usage"], json!({"status":"absent"}));
    }

    #[test]
    fn usage_rows_name_the_phase_a_killed_run_was_in() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("usage.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE command_log (ts INTEGER, command TEXT, args_summary TEXT)",
        )
        .unwrap();
        let start = time::parse_since(SINCE).unwrap();
        for (at, command, summary) in [
            (start - 1, "hook-remind", r#"{"hook":"unfinished"}"#),
            (start, "hook-remind", r#"{"hook":"none"}"#),
            (
                start + 1,
                "hook-remind",
                r#"{"hook":"none","slow_phase":"git","slow_phase_ms":2,"before_main_ms":2760}"#,
            ),
            (
                start + 2,
                "hook-remind",
                r#"{"hook":"unfinished","phase":"reminders","io_full_avg10":70.36}"#,
            ),
            (start + 3, "hook-remind", "not json"),
            (start + 4, "hook-suggest", r#"{"hook":"fired"}"#),
        ] {
            conn.execute(
                "INSERT INTO command_log VALUES (?1, ?2, ?3)",
                rusqlite::params![at, command, summary],
            )
            .unwrap();
        }
        let usage = read_usage(&db, start, time::parse_since(UNTIL).unwrap()).unwrap();
        assert_eq!(usage["rows"], 4);
        assert_eq!(
            usage["outcomes"],
            json!({"none":2,"unfinished":1,"unreadable":1})
        );
        assert_eq!(usage["unfinished"][0]["phase"], "reminders");
        assert_eq!(usage["unfinished"][0]["io_full_avg10"], 70.36);
        assert_eq!(usage["slow"][0]["before_main_ms"], 2760);
        assert_eq!(usage["slow"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_window_needs_an_offset_and_an_order() {
        let tmp = tempfile::tempdir().unwrap();
        let run = |since: &str, until: Option<&str>| {
            scan(tmp.path(), &tmp.path().join("x.db"), since, until, 0).unwrap_err()
        };
        assert!(run("2026-12-24T00:00:00", Some(UNTIL)).contains("--since"));
        assert!(run(SINCE, Some("2026-12-26")).contains("--until 2026-12-26"));
        assert!(run(UNTIL, Some(SINCE)).contains("before"));
    }
}
