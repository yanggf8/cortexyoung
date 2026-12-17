//! Test stand-in for the `aib` board client (#21 §4.2, #32 §5): never installed. A test
//! links it into a temporary directory under the name `aib` and puts that directory first on
//! `PATH`, so no test ever reaches the real board.
//!
//! It answers only the one call cort makes -- `pending --all-boards --to <names> --reader
//! <first> --json` since #32, and the pre-#32 `pending --all-boards --to-me --json` for the
//! direct `run_board` tests; anything else is a usage error, exit 2, as the real client's
//! is. Every run records its arguments (one per line) to `FAKE_AIB_ARGFILE` when that is
//! set, so a test can prove which `--to`/`--reader` a run used and that no other verb was
//! called. Knobs, from its environment: `FAKE_AIB_JSON=<file>` prints the file,
//! `FAKE_AIB_EXIT=<n>` exits with it after printing, and `FAKE_AIB_HANG=1` starts a copy of
//! itself (`FAKE_AIB_CHILD=1`, which only sleeps), writes that child's pid to
//! `FAKE_AIB_PIDFILE`, then sleeps.
//! `FAKE_AIB_LEAVE_CHILD=1` starts the same child but exits normally, testing wrapper cleanup.
//! `FAKE_AIB_DELAY_MS=<n>` delays the answer to test configurable timeouts.

use std::io::Write;
use std::process::Command;
use std::time::Duration;

const SLEEP: Duration = Duration::from_secs(60);

fn main() {
    if std::env::var_os("FAKE_AIB_CHILD").is_some() {
        std::thread::sleep(SLEEP);
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(path) = std::env::var_os("FAKE_AIB_ARGFILE") {
        // One record per invocation, appended: a test can count the calls it caused
        // (#32 review).
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = file.write_all(args.join("\n").as_bytes());
            let _ = file.write_all(b"\n\n");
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
    if !(to_me || to_reader) {
        std::process::exit(2);
    }
    let hang = std::env::var_os("FAKE_AIB_HANG").is_some();
    if let Some(ms) = std::env::var("FAKE_AIB_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
    if hang || std::env::var_os("FAKE_AIB_LEAVE_CHILD").is_some() {
        // The child inherits this process's group and its stdout pipe, as a wrapper's
        // real client would.
        let child = std::env::current_exe()
            .and_then(|exe| Command::new(exe).env("FAKE_AIB_CHILD", "1").spawn());
        if let (Ok(child), Some(path)) = (child, std::env::var_os("FAKE_AIB_PIDFILE")) {
            let _ = std::fs::write(path, child.id().to_string());
        }
        if hang {
            std::thread::sleep(SLEEP);
            return;
        }
    }
    if let Some(path) = std::env::var_os("FAKE_AIB_JSON") {
        if let Ok(bytes) = std::fs::read(path) {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&bytes);
            let _ = out.flush();
        }
    }
    let code = std::env::var("FAKE_AIB_EXIT")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0);
    std::process::exit(code);
}
