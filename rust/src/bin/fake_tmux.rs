//! Test stand-in for `tmux` (#32 §5): never installed. `cort` resolves its pane's
//! `session:window` by running `tmux display-message -p -t <pane>
//! #{session_name}:#{window_name}`; a test links this binary under the name `tmux` first
//! on `PATH` and sets `FAKE_TMUX_TARGET` to the target it wants that pane to answer with,
//! so no test ever needs a real tmux server. It records its arguments (one per line) to
//! `FAKE_TMUX_ARGFILE` when that is set, prints the target, and exits 0.

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(path) = std::env::var_os("FAKE_TMUX_ARGFILE") {
        let _ = std::fs::write(path, args.join("\n"));
    }
    let target = std::env::var("FAKE_TMUX_TARGET")
        .ok()
        .and_then(|t| (!t.trim().is_empty()).then(|| t.trim().to_string()))
        .unwrap_or_else(|| "default:main".to_string());
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{target}");
}
