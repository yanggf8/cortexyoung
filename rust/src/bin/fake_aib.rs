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
//! testing wrapper cleanup. One knob spans both calls rather than one of them:
//! `FAKE_AIB_RENDEZVOUS=<dir>` makes each call answer only once **both** concurrent
//! calls have started -- it drops a marker file in the directory and waits for the
//! partner's, bounded by `FAKE_AIB_RENDEZVOUS_WAIT_MS` (default 4000 ms; unset,
//! invalid or zero uses the default) so a missing partner answers late, never hangs --
//! proving the two calls overlap, which a delay knob cannot: a sequential
//! implementation meets any per-call deadline too.
//!
//! Linked under the name `claudecat` it answers the one call #38 makes instead,
//! `fleet whoami --as <host>/<session> --json`: it records its arguments (to `FAKE_CLAUDECAT_ARGFILE`, apart
//! from the board calls' record), prints `FAKE_CLAUDECAT_JSON=<file>` (unset: `{"known":false}`) and exits with
//! `FAKE_CLAUDECAT_EXIT` (default 0); any other call is a usage error, exit 2.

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
    let called_as = std::env::args_os()
        .next()
        .map(std::path::PathBuf::from)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    if called_as == "claudecat" {
        return claudecat();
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
    // A rendezvous (#32 part 2 §5): answer only once both concurrent calls have
    // started -- each call drops a marker in the directory and waits for the
    // partner's, bounded so a missing partner answers late, never hangs. A delay
    // knob cannot prove the calls overlap: a sequential implementation meets any
    // per-call deadline too, while here it waits for a partner that never starts.
    if let Some(dir) = std::env::var_os("FAKE_AIB_RENDEZVOUS") {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(
            std::path::Path::new(&dir).join(format!("{}.started", std::process::id())),
            b"",
        );
        let wait = std::env::var("FAKE_AIB_RENDEZVOUS_WAIT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(4000);
        let deadline = std::time::Instant::now() + Duration::from_millis(wait);
        while std::time::Instant::now() < deadline {
            let started = std::fs::read_dir(&dir)
                .map(|entries| entries.filter_map(|entry| entry.ok()).count())
                .unwrap_or(0);
            if started >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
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

/// The `claudecat fleet whoami` stand-in (#38).
fn claudecat() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(path) = std::env::var_os("FAKE_CLAUDECAT_ARGFILE") {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = file.write_all(format!("{}\n\n", args.join("\n")).as_bytes());
        }
    }
    if let (Some(path), Ok(dir)) = (
        std::env::var_os("FAKE_CLAUDECAT_CWDFILE"),
        std::env::current_dir(),
    ) {
        let _ = std::fs::write(path, dir.to_string_lossy().as_bytes());
    }
    let whoami = args.len() == 5
        && args[0] == "fleet"
        && args[1] == "whoami"
        && args[2] == "--as"
        && args[4] == "--json";
    if !whoami {
        std::process::exit(2);
    }
    let answer = std::env::var_os("FAKE_CLAUDECAT_JSON")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_else(|| r#"{"known":false}"#.to_string());
    print!("{answer}");
    let _ = std::io::stdout().flush();
    let code = std::env::var("FAKE_CLAUDECAT_EXIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    std::process::exit(code);
}
