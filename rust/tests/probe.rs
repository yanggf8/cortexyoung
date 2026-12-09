//! Tests for `cort::probe`: the probe runner (process group, timeout, budget) and the
//! local trust file. Probe timeouts stay at or under 300 ms so the suite stays fast;
//! the killed `sleep 30` commands never get to run that long.

use cort::probe::{run_probes, run_probes_with_shell, ProbeOutcome, ProbeSpec, Trust, TrustError};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The root most tests run probes from: cwd is irrelevant to them, and `/` is read-only
/// everywhere this suite runs.
fn slash() -> &'static Path {
    Path::new("/")
}

fn spec(name: &str, cmd: &str) -> ProbeSpec {
    ProbeSpec {
        name: name.to_string(),
        cmd: cmd.to_string(),
        expect: None,
    }
}

/// A trust list covering exactly these commands: the runner tests expect them to run.
fn trusting(specs: &[ProbeSpec]) -> Trust {
    Trust::from_commands(specs.iter().map(|s| Trust::hash(&s.cmd)).collect())
}

fn one(cmd: &str, per_probe: Duration, total: Duration) -> (ProbeOutcome, Option<i32>) {
    let specs = [spec("solo", cmd)];
    let results = run_probes(slash(), &specs, &trusting(&specs), per_probe, total);
    let r = &results[0];
    (r.outcome, r.exit_code)
}

#[test]
fn trust_load_missing_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let trust = Trust::load(dir.path()).unwrap();
    assert!(!trust.is_trusted("anything"));
    assert_eq!(trust.len(), 0);
}

#[test]
fn trust_load_invalid_file_is_an_error_value() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        "not json",
        "",
        "[123]",
        r#"["zz"]"#,
        r#"[{"a":1}]"#,
        r#"{"version":1}"#,
    ] {
        std::fs::write(Trust::path(dir.path()), bad).unwrap();
        match Trust::load(dir.path()) {
            Err(TrustError::Invalid(_)) => {}
            other => panic!("{bad:?} must be invalid, got {other:?}"),
        }
    }
}

#[test]
fn trust_write_is_atomic_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let hashes = BTreeSet::from([Trust::hash("echo one"), Trust::hash("echo two")]);
    Trust::write(dir.path(), &hashes).unwrap();
    let trust = Trust::load(dir.path()).unwrap();
    assert!(trust.is_trusted("echo one"));
    assert!(trust.is_trusted("echo two"));
    assert!(!trust.is_trusted("echo three"));
    assert_eq!(trust.len(), 2);
    // No temp file is left behind: the write is a temp file plus rename.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "wake-trust.json")
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    // Rewriting replaces the set instead of duplicating rows.
    let again = BTreeSet::from([Trust::hash("echo one")]);
    Trust::write(dir.path(), &again).unwrap();
    assert_eq!(Trust::load(dir.path()).unwrap().len(), 1);
    // The stored file is the JSON list the ticket names.
    let body = std::fs::read_to_string(Trust::path(dir.path())).unwrap();
    let parsed: Vec<String> = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed, vec![Trust::hash("echo one")]);
    // The atomic writer creates the directory it writes into (the data-dir helper's
    // temp-plus-rename path), so a first run on a fresh machine needs no mkdir.
    let nested = dir.path().join("nested");
    Trust::write(&nested, &BTreeSet::from([Trust::hash("true")])).unwrap();
    assert!(Trust::load(&nested).unwrap().is_trusted("true"));
}

#[test]
fn trust_hash_is_sha256_of_the_command_bytes() {
    // Pinned externally (`printf 'true' | sha256sum`): the trust entry is the digest of
    // the exact command bytes, so the same command hashes alike on every machine.
    assert_eq!(
        Trust::hash("true"),
        "b5bea41b6c623f7c09f1bf24dcae58ebab3c0cdd90ad966bc43a45b44867e12b"
    );
    assert_eq!(Trust::sha8("true"), "b5bea41b");
    assert_eq!(Trust::hash("true").len(), 64);
    assert!(Trust::hash("true").chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn exit_zero_without_expect_is_ok() {
    let (outcome, code) = one("echo hello", Duration::from_secs(2), Duration::from_secs(5));
    assert_eq!(outcome, ProbeOutcome::Ok);
    assert_eq!(code, Some(0));
}

#[test]
fn expect_matching_stdout_is_ok() {
    let specs = [ProbeSpec {
        name: "match".into(),
        cmd: "echo hello".into(),
        expect: Some("el+o".into()),
    }];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok);
    // The match is a search anywhere in stdout, not anchored.
    let specs = [ProbeSpec {
        name: "match".into(),
        cmd: "echo hello".into(),
        expect: Some("hel".into()),
    }];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok);
}

#[test]
fn expect_mismatch_is_missing_with_the_exit_code() {
    let specs = [ProbeSpec {
        name: "mismatch".into(),
        cmd: "echo hello".into(),
        expect: Some("^world$".into()),
    }];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Missing);
    assert_eq!(results[0].exit_code, Some(0));
}

#[test]
fn non_zero_exit_is_missing_with_the_exit_code() {
    let (outcome, code) = one("exit 3", Duration::from_secs(2), Duration::from_secs(5));
    assert_eq!(outcome, ProbeOutcome::Missing);
    assert_eq!(code, Some(3));
}

#[test]
fn stdout_is_captured_up_to_16_kib_and_the_writer_drains() {
    // The sentinel sits at the END of the output: inside the 16 KiB cap it is captured and
    // matches, past it it is not. The 40 000 bytes before it also prove the drain -- a
    // reader that stopped at the cap would leave the writer blocked on the pipe forever
    // and the probe would time out instead of exiting.
    let run = |cmd: &str| {
        let specs = [ProbeSpec {
            name: "big".into(),
            cmd: cmd.to_string(),
            expect: Some("end-sentinel".to_string()),
        }];
        run_probes(
            slash(),
            &specs,
            &trusting(&specs),
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
    };
    assert_eq!(
        run("head -c 1000 /dev/zero | tr '\\0' x; echo end-sentinel")[0].outcome,
        ProbeOutcome::Ok
    );
    assert_eq!(
        run("head -c 40000 /dev/zero | tr '\\0' x; echo end-sentinel")[0].outcome,
        ProbeOutcome::Missing
    );
}

/// Poll `kill -0 <pid>` until it fails (the process is gone), at most `deadline`.
/// The temp dir as one single-quoted shell word: tempfile paths carry no quote
/// characters, and a quoted path beats an inherited env var, which races between
/// the parallel tests of this file.
fn sh(dir: &Path) -> String {
    format!("'{}'", dir.display())
}

fn assert_gone(pid: &str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let alive = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -0 {pid} 2>/dev/null"))
            .status()
            .unwrap()
            .success();
        if !alive {
            return;
        }
        assert!(Instant::now() < deadline, "{what} (pid {pid}) still alive");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pids_written_by(dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join("pids")).unwrap_or_default();
    text.split_whitespace().map(str::to_string).collect()
}

#[test]
fn timeout_kills_the_probe_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let specs = [spec(
        "sleepy",
        &format!("echo $$ > {}/pids; sleep 30", sh(dir.path())),
    )];
    let started = Instant::now();
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_millis(200),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Timeout);
    assert_eq!(results[0].exit_code, None);
    // A 30 s sleep stopped inside the 200 ms budget (plus scheduling slack).
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    for pid in pids_written_by(dir.path()) {
        assert_gone(&pid, "the timed-out probe");
    }
}

#[test]
fn timeout_kills_a_background_fork_in_the_group_too() {
    let dir = tempfile::tempdir().unwrap();
    let specs = [spec(
        "forky",
        &format!(
            "echo $$ > {0}/pids; sleep 30 & echo $! >> {0}/pids; sleep 30",
            sh(dir.path())
        ),
    )];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_millis(200),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Timeout);
    let pids = pids_written_by(dir.path());
    assert_eq!(
        pids.len(),
        2,
        "the probe must report its own pid and the fork's"
    );
    for pid in &pids {
        assert_gone(pid, "the background fork");
    }
}

#[test]
fn untrusted_probe_is_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = format!("touch {}/ran; echo $$", sh(dir.path()));
    let trust = Trust::empty();
    let results = run_probes(
        slash(),
        &[spec("ghost", &cmd)],
        &trust,
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Untrusted);
    assert_eq!(results[0].exit_code, None);
    assert!(
        !dir.path().join("ran").exists(),
        "an untrusted probe must not run"
    );
    // A trusted copy of the same command runs.
    let trusted = Trust::from_commands(BTreeSet::from([Trust::hash(&cmd)]));
    let results = run_probes(
        slash(),
        &[spec("ghost", &cmd)],
        &trusted,
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok);
    assert!(dir.path().join("ran").exists());
}

#[test]
fn a_probe_past_the_total_budget_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let specs = [
        spec("a-slow", "sleep 1"),
        spec("b-marker", &format!("touch {}/too-late", sh(dir.path()))),
    ];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_millis(500),
        Duration::from_millis(150),
    );
    assert_eq!(results[0].name, "a-slow");
    // The first probe's own budget (500 ms) is clamped by the remaining total (150 ms),
    // so it dies at the total, not at its own deadline.
    assert_eq!(results[0].outcome, ProbeOutcome::Timeout, "{results:?}");
    assert_eq!(results[1].name, "b-marker");
    assert_eq!(results[1].outcome, ProbeOutcome::Skipped);
    assert_eq!(results[1].exit_code, None);
    assert!(
        !dir.path().join("too-late").exists(),
        "a skipped probe must not run"
    );
}

#[test]
fn a_probe_started_late_dies_at_the_total_not_its_own_deadline() {
    // per_probe would give the probe a full second; the whole run only has 300 ms. The
    // probe must be killed at the total (plus the read grace), not at its own deadline.
    let specs = [spec("late", "sleep 5")];
    let t0 = std::time::Instant::now();
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(1),
        Duration::from_millis(300),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Timeout, "{results:?}");
    assert!(
        t0.elapsed() < Duration::from_millis(600),
        "run_probes took {:?}; the total budget was 300 ms",
        t0.elapsed()
    );
}

#[test]
fn second_probe_is_clamped_to_remaining_total() {
    // Without the clamp `b` would run to its 2 s per-probe limit. The total is wide because a
    // macOS runner spent the whole 260 ms total it used to have on `sleep 0.14` alone and
    // skipped `b` (CI run 48279476162, 2026-12-09); the 1.5 s bound still sits well under 2 s.
    let specs = [spec("a", "sleep 0.05"), spec("b", "sleep 5")];
    let started = Instant::now();
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_millis(400),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok, "{results:?}");
    assert_eq!(results[1].outcome, ProbeOutcome::Timeout, "{results:?}");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn no_process_outlives_an_ok_probe() {
    // The probe exits 0 and prints `ok`, leaving a background `sleep 30` behind in its
    // process group. The runner kills the group after the leader's normal exit too, so
    // nothing the probe forked outlives it -- and the result still grades `ok`.
    let dir = tempfile::tempdir().unwrap();
    let specs = [ProbeSpec {
        name: "leaver".into(),
        cmd: format!(
            "echo $$ > {0}/pids; sleep 30 & echo $! >> {0}/pids; echo ok",
            sh(dir.path())
        ),
        expect: Some("ok".into()),
    }];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok, "{results:?}");
    assert_eq!(results[0].exit_code, Some(0));
    let pids = pids_written_by(dir.path());
    assert_eq!(
        pids.len(),
        2,
        "the probe must report its own pid and the fork's"
    );
    for pid in &pids {
        assert_gone(pid, "the background child an ok probe left");
    }
}

#[test]
fn stdout_read_keeps_a_grace_floor_after_exit() {
    // An escaped child delivers its bytes only after the leader has exited. macOS has no
    // `setsid` binary (CI run 48277953938 read Missing there), so the test skips without it.
    if !Command::new("setsid")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        eprintln!("SKIP: setsid not available");
        return;
    }
    let specs = [ProbeSpec {
        name: "grace".into(),
        cmd: "setsid sh -c 'sleep 0.05; echo ok' & sleep 0.02".into(),
        expect: Some("ok".into()),
    }];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_millis(400),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok, "{results:?}");
}

#[test]
fn spawn_failure_is_error_not_missing() {
    let specs = [spec("broken", "echo hi")];
    let results = run_probes_with_shell(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(1),
        Duration::from_secs(2),
        "/nonexistent-cort-shell-xyz",
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Error, "{results:?}");
    assert_eq!(results[0].exit_code, None);
    let reason = results[0].reason.as_deref().unwrap_or("");
    assert!(reason.contains("/nonexistent-cort-shell-xyz"), "{reason}");
}

#[test]
fn probes_run_with_the_root_as_cwd() {
    // A marker file in the root: a probe with a relative path sees the root, so the same
    // command means the same thing on every machine.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("marker"), b"").unwrap();
    let specs = [ProbeSpec {
        name: "cwd".into(),
        cmd: "[ -f marker ] && echo here".into(),
        expect: Some("here".into()),
    }];
    let results = run_probes(
        dir.path(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Ok, "{results:?}");
    // From another root the marker is absent: the check fails there.
    let elsewhere = tempfile::tempdir().unwrap();
    let results = run_probes(
        elsewhere.path(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    assert_eq!(results[0].outcome, ProbeOutcome::Missing, "{results:?}");
}

#[test]
fn bytes_already_read_survive_a_pipe_holder_past_the_grace() {
    // setsid detaches the child from the probe's process group, so no group kill reaches
    // it and it holds the stdout pipe past every grace. The run must still end within
    // budget + grace + kill-wait, graded on the bytes that did arrive.
    if !Command::new("setsid")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        eprintln!("SKIP: setsid not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("daemon-pid");
    let specs = [ProbeSpec {
        name: "daemon-leaver".into(),
        cmd: format!("echo early-bytes; setsid sh -c 'echo $$ > {}; exec sleep 5' & while [ ! -s {} ]; do sleep 0.01; done", sh(&marker), sh(&marker)),
        expect: Some("early-bytes".into()),
    }];
    let t0 = Instant::now();
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_millis(400),
        Duration::from_secs(2),
    );
    let pid = std::fs::read_to_string(marker).unwrap();
    let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    assert_eq!(results[0].outcome, ProbeOutcome::Ok, "{results:?}");
    assert!(
        t0.elapsed() < Duration::from_millis(300),
        "took {:?}",
        t0.elapsed()
    );
}

#[test]
fn probes_run_sequentially_in_name_order() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("order");
    std::fs::write(&marker, "").unwrap();
    let append = |name: &str| format!("echo {name} >> {}/order; sleep 0.05", sh(dir.path()));
    // Handed over out of name order; they must still run in name order, one at a time.
    let specs = [
        spec("zulu", &append("zulu")),
        spec("alpha", &append("alpha")),
    ];
    let results = run_probes(
        slash(),
        &specs,
        &trusting(&specs),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let order = std::fs::read_to_string(&marker).unwrap();
    let lines: Vec<&str> = order.lines().collect();
    assert_eq!(lines, ["alpha", "zulu"], "{order}");
    assert_eq!(results[0].name, "alpha");
    assert_eq!(results[1].name, "zulu");
}
