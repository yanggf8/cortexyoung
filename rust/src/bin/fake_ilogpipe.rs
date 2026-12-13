//! Test stand-in for the external `ilogpipe` log-triage client: never installed. A test
//! drives it by path (or links it under the name `ilogpipe` and puts that directory first
//! on `PATH`), so no test ever reaches the real endpoint.
//!
//! It answers only the one call cort makes (`--json`, log text on stdin); anything else is
//! a usage error, exit 2, as the real client's is. Knobs, from its environment:
//! `FAKE_ILOGPIPE_STDIN=<file>` writes the stdin it received there, `FAKE_ILOGPIPE_JSON=<file>`
//! prints the file, `FAKE_ILOGPIPE_EXIT=<n>` exits with it after printing, and
//! `FAKE_ILOGPIPE_HANG=1` sleeps after reading stdin, to test the caller's bound.

use std::io::{Read, Write};
use std::time::Duration;

const SLEEP: Duration = Duration::from_secs(60);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args != ["--json"] {
        std::process::exit(2);
    }
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    if let Some(path) = std::env::var_os("FAKE_ILOGPIPE_STDIN") {
        let _ = std::fs::write(path, &input);
    }
    if std::env::var_os("FAKE_ILOGPIPE_HANG").is_some() {
        std::thread::sleep(SLEEP);
        return;
    }
    if let Some(path) = std::env::var_os("FAKE_ILOGPIPE_JSON") {
        if let Ok(bytes) = std::fs::read(path) {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&bytes);
            let _ = out.flush();
        }
    }
    let code = std::env::var("FAKE_ILOGPIPE_EXIT")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0);
    std::process::exit(code);
}
