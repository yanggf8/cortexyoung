//! Test stand-in for the `aib` board client (#21 §4.2, #32 §5): never installed. A test
//! links it into a temporary directory under the name `aib` and puts that directory first on
//! `PATH`, so no test ever reaches the real board.
//!
//! It answers only the calls cort makes -- `pending --all-boards --to <names> --reader
//! <first> --json` and `dispatch list --all-boards --to <names> --reader <first> --json`
//! since #32 part 2, and the pre-#32 `pending --all-boards --to-me --json` for the
//! direct `run_board` tests; anything else is a usage error, exit 2, as the real client's
//! is. Every run records its arguments (one block per invocation, appended in one
//! write, so the two concurrent calls cannot interleave a record) to `FAKE_AIB_ARGFILE`
//! when that is set, so a test can prove which `--to`/`--reader` a run used, that both
//! calls used the same names, and that no other verb was called. Knobs, from its
//! environment: `FAKE_AIB_JSON=<file>` prints the file (the pending answer), and
//! `FAKE_AIB_DISPATCH_JSON=<file>` the dispatch answer -- unset it answers
//! `{"to":[],"reader":"","truncated":false,"dispatches":[]}`, never the pending answer.
//! Every other knob (`EXIT`, `DELAY_MS`, `HANG`, `PIDFILE`) is read with the call's own
//! prefix first (`FAKE_AIB_PENDING_<k>` / `FAKE_AIB_DISPATCH_<k>`), then the generic
//! `FAKE_AIB_<k>`: `EXIT=<n>` exits with it after printing, `DELAY_MS=<n>` delays the
//! answer to test configurable timeouts, `HANG=1` starts a copy of itself
//! (`FAKE_AIB_CHILD=1`, which only sleeps), writes that child's pid to the `PIDFILE`,
//! then sleeps. `FAKE_AIB_LEAVE_CHILD=1` starts the same child but exits normally,
//! testing wrapper cleanup.

use std::io::Write;
use std::process::Command;
use std::time::Duration;

const SLEEP: Duration = Duration::from_secs(60);
/// The answer an unset `FAKE_AIB_DISPATCH_JSON` gives (#32 part 2 §1): an empty,
/// complete dispatch list, never the pending answer a test set for the mail call.
const EMPTY_DISPATCHES: &str = r#"{"to":[],"reader":"","truncated":false,"dispatches":[]}"#;

fn main() {
    if std::env::var_os("FAKE_AIB_CHILD").is_some() {
        std::thread::sleep(SLEEP);
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(path) = std::env::var_os("FAKE_AIB_ARGFILE") {
        // One record per invocation, appended in a single write (#32 review item 14):
        // the two calls run at the same time, so two writes could interleave.
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = file.write_all(format!("{}\n\n", args.join("\n")).as_bytes());
        }
    }
    let to_me = args == ["pending", "--all-boards", "--to-me", "--json"];
    let to_reader = args.len() == 7
        && args[0] == "pending"
        && args[1] == "--all-boards"
        && args[2] == "--to"
        && args[4] == "--reader"
        && args[5] == args[3].split(',').next().unwrap_or_default()
        && args[6] == "--json";
    let dispatch_list = args.len() == 8
        && args[0] == "dispatch"
        && args[1] == "list"
        && args[2] == "--all-boards"
        && args[3] == "--to"
        && args[5] == "--reader"
        && args[6] == args[4].split(',').next().unwrap_or_default()
        && args[7] == "--json";
    if !(to_me || to_reader || dispatch_list) {
        std::process::exit(2);
    }
    // Each call's own knob first (`FAKE_AIB_PENDING_<k>` / `FAKE_AIB_DISPATCH_<k>`),
    // then the generic one, so a test can fail or stall one call alone.
    let knob = |key: &str| -> Option<String> {
        let prefix = if dispatch_list {
            "FAKE_AIB_DISPATCH_"
        } else {
            "FAKE_AIB_PENDING_"
        };
        std::env::var(format!("{prefix}{key}"))
            .ok()
            .or_else(|| std::env::var(format!("FAKE_AIB_{key}")).ok())
    };
    if let Some(ms) = knob("DELAY_MS").and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let hang = knob("HANG").is_some();
    let leave_child = knob("LEAVE_CHILD").is_some();
    if hang || leave_child {
        // The child inherits this process's group and its stdout pipe, as a wrapper's
        // real client would.
        let child = std::env::current_exe()
            .and_then(|exe| Command::new(exe).env("FAKE_AIB_CHILD", "1").spawn());
        if let (Ok(child), Some(path)) = (child, knob("PIDFILE")) {
            let _ = std::fs::write(path, child.id().to_string());
        }
        if hang {
            std::thread::sleep(SLEEP);
            return;
        }
    }
    let answer: Option<Vec<u8>> = if dispatch_list {
        match std::env::var_os("FAKE_AIB_DISPATCH_JSON") {
            Some(path) => std::fs::read(path).ok(),
            // Never the generic `FAKE_AIB_JSON`: that is the mail answer's shape, and
            // the dispatch call would read it as a bad answer.
            None => Some(EMPTY_DISPATCHES.as_bytes().to_vec()),
        }
    } else {
        std::env::var_os("FAKE_AIB_PENDING_JSON")
            .or_else(|| std::env::var_os("FAKE_AIB_JSON"))
            .and_then(|path| std::fs::read(path).ok())
    };
    if let Some(bytes) = answer {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&bytes);
        let _ = out.flush();
    }
    let code = knob("EXIT")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0);
    std::process::exit(code);
}
