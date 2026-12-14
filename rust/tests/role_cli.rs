//! `cort role` at the command line, with no network: the memory database is never configured,
//! so every verb that gets past its own argument checks stops at the config -- and the checks
//! that need no network (the role-name rule, `--as`'s value) refuse before the config is read.

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    memory: PathBuf,
    cache: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("demo");
        let memory = root.join("memory-data");
        let cache = root.join("cache");
        let home = root.join("home");
        for path in [&repo, &home] {
            fs::create_dir_all(path).unwrap();
        }
        assert!(Command::new("git")
            .arg("init")
            .arg(&repo)
            .output()
            .unwrap()
            .status
            .success());
        assert!(Command::new("git")
            .current_dir(&repo)
            .args(["remote", "add", "origin", "https://example.com/demo.git"])
            .output()
            .unwrap()
            .status
            .success());
        Self {
            _temp: temp,
            repo,
            memory,
            cache,
            home,
        }
    }

    fn run(&self, args: &[&str]) -> (Output, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&self.repo)
            .env("CORT_MEMORY_DIR", &self.memory)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("HOME", &self.home)
            .env_remove("CORT_MEMORY_PROJECT")
            .env_remove("CLAUDECAT_MEMORY_PROJECT")
            .env_remove("CORT_ACCOUNT")
            .env_remove("CLAUDE_CONFIG_DIR")
            .args(args)
            .output()
            .unwrap();
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            if output.stdout.is_empty() {
                return Value::Null;
            }
            panic!(
                "stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, value)
    }

    fn assert_unconfigured(&self, args: &[&str]) {
        let (output, value) = self.run(args);
        assert!(!output.status.success(), "{args:?}");
        if value.is_null() {
            // A `--format lean` error is one stderr line and nothing on stdout (issue #12).
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
            assert!(
                stderr.starts_with("error: memory_error ") && stderr.contains("not configured"),
                "{args:?}: {stderr}"
            );
            return;
        }
        assert_eq!(value["error"], "memory_error", "{args:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{args:?}: {message}");
    }
}

#[test]
fn role_help_lists_the_verbs() {
    let f = Fixture::new();
    for args in [
        vec!["role", "--help"],
        vec!["role", "-h"],
        vec!["role", "help"],
    ] {
        let (output, value) = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(value["usage"], "cort role <command> [options]");
        let mut verbs: Vec<&str> = value["commands"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        verbs.sort();
        assert_eq!(
            verbs,
            [
                "assign", "claim", "define", "release", "renew", "show", "unassign", "undefine",
                "who"
            ],
            "{args:?}"
        );
        let define = value["commands"]["define"].as_str().unwrap();
        for flag in [
            "--duties",
            "--keeps",
            "--may",
            "--must-not",
            "--answers-to",
            "--if-coordinator-absent",
            "--deputy",
            "--model",
            "--account",
            "--host-kind",
            "--stale-after",
            "--priority",
            "--quote",
            "--harness",
            "--root",
            "--format",
        ] {
            assert!(define.contains(flag), "{define} lacks {flag}");
        }
        let claim = value["commands"]["claim"].as_str().unwrap();
        for flag in ["--session", "--model", "--account"] {
            assert!(claim.contains(flag), "{claim} lacks {flag}");
        }
        let release = value["commands"]["release"].as_str().unwrap();
        for flag in ["--holder", "--why", "--as"] {
            assert!(release.contains(flag), "{release} lacks {flag}");
        }
        let renew = value["commands"]["renew"].as_str().unwrap();
        assert!(renew.contains("--background"), "{renew}");
    }
    let (_, value) = f.run(&["role", "claim", "--help"]);
    let keys: Vec<&String> = value["commands"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["claim"]);
    let note = value["note"].as_str().unwrap();
    assert!(note.contains("[a-z0-9][a-z0-9-]{0,39}"), "{note}");
    assert!(!f.cache.exists(), "--help must not touch the cache");
}

#[test]
fn top_level_usage_lists_role() {
    let f = Fixture::new();
    let (output, value) = f.run(&["--help"]);
    assert!(output.status.success());
    let line = value["commands"]["role"].as_str().unwrap();
    for verb in [
        "define", "undefine", "show", "assign", "unassign", "claim", "release", "renew", "who",
    ] {
        assert!(line.contains(verb), "{line}");
    }
    assert!(line.contains("cort role --help"), "{line}");
    let (_, value) = f.run(&["nonsense"]);
    assert!(value["detail"]["known"]
        .as_array()
        .unwrap()
        .contains(&json!("role")));
}

#[test]
fn invalid_names_and_as_values_refused_before_the_config() {
    let f = Fixture::new();
    for bad in ["Bad_Name", "中文", &"x".repeat(41)] {
        for args in [
            vec!["role", "define", bad],
            vec!["role", "claim", bad],
            vec!["role", "assign", bad, "--host", "nuc"],
            vec!["role", "show", bad],
        ] {
            let (output, value) = f.run(&args);
            assert!(!output.status.success(), "{bad}: {args:?}");
            assert_eq!(value["error"], "memory_error", "{bad}: {args:?}: {value}");
            let message = value["detail"]["message"].as_str().unwrap();
            assert!(message.starts_with("role_name_invalid"), "{bad}: {value}");
        }
    }
    // `--answers-to` names a role, so it obeys the same rule.
    let (_, value) = f.run(&["role", "define", "dev", "--answers-to", "Human Role"]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("role_name_invalid"), "{value}");
    // `--as` accepts only `human` or `agent-proposal`, as a clap value; a host with control
    // characters and a too-long why are refused the same pre-network way.
    let (_, value) = f.run(&["role", "assign", "dev", "--host", "nuc", "--as", "robot"]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    let (_, value) = f.run(&["role", "assign", "dev", "--host", "zebra\nhost"]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("role_control_chars"), "{value}");
    let (_, value) = f.run(&["role", "release", "dev", "--why", &"x".repeat(301)]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("role_too_long"), "{value}");
}

#[test]
fn unconfigured_verbs_report_the_memory_config_error() {
    let f = Fixture::new();
    f.assert_unconfigured(&["role", "show"]);
    f.assert_unconfigured(&["role", "show", "coordinator"]);
    f.assert_unconfigured(&["role", "who"]);
    // #23: `-f json` is the machine-readable contract form (and the default); the flag is
    // accepted on who exactly as on every other verb, so both spellings reach the config.
    f.assert_unconfigured(&["role", "who", "-f", "json"]);
    f.assert_unconfigured(&["role", "who", "--format", "json"]);
    f.assert_unconfigured(&["role", "who", "-f", "lean"]);
    f.assert_unconfigured(&[
        "role",
        "define",
        "coordinator",
        "--duties",
        "run the fleet",
        "--stale-after",
        "15",
        "--deputy",
    ]);
    f.assert_unconfigured(&["role", "assign", "dev", "--host", "nuc"]);
    f.assert_unconfigured(&["role", "unassign", "dev", "--host", "nuc"]);
    f.assert_unconfigured(&["role", "undefine", "dev"]);
    f.assert_unconfigured(&["role", "claim", "dev"]);
    f.assert_unconfigured(&[
        "role",
        "claim",
        "dev",
        "--session",
        "s1",
        "--model",
        "glm-5.3",
        "--account",
        "yanggf",
    ]);
    f.assert_unconfigured(&["role", "release", "dev", "--why", "done"]);
    f.assert_unconfigured(&["role", "renew"]);
    f.assert_unconfigured(&["role", "renew", "--session", "s1"]);
}

#[test]
fn usage_row_records_the_verb_only() {
    let f = Fixture::new();
    for args in [
        vec![
            "role",
            "define",
            "dev",
            "--duties",
            "zebra duties quokka",
            "--quote",
            "the zebra said",
            "--host-kind",
            "quokka-box",
        ],
        vec![
            "role",
            "claim",
            "dev",
            "--session",
            "zebra-session",
            "--account",
            "quokka-account",
        ],
        vec![
            "role",
            "assign",
            "dev",
            "--host",
            "zebra-host",
            "--session",
            "zebra-session",
        ],
        vec![
            "role",
            "unassign",
            "dev",
            "--host",
            "zebra-host",
            "--session",
            "zebra-session",
        ],
        vec![
            "role",
            "release",
            "dev",
            "--session",
            "zebra-session",
            "--why",
            "zebra why",
        ],
        vec!["role", "renew", "--session", "zebra-session"],
        vec!["role", "show"],
        vec!["role", "who"],
    ] {
        let (output, _) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
    }
    let db = fs::read(f.cache.join("usage.db")).unwrap();
    let bytes = String::from_utf8_lossy(&db);
    for verb in [
        "define", "claim", "assign", "unassign", "release", "renew", "show", "who",
    ] {
        assert!(
            bytes.contains(&format!("\"verb\":\"{verb}\"")),
            "{verb} not recorded"
        );
    }
    for word in ["zebra", "quokka"] {
        assert!(!bytes.contains(word), "{word} leaked into usage.db");
    }
}

#[test]
fn renew_background_prints_nothing_and_exits_zero_on_every_path() {
    let f = Fixture::new();
    // Unconfigured: the renew fails, and the background path still prints nothing, exits 0.
    let output = Command::new(env!("CARGO_BIN_EXE_cort"))
        .current_dir(&f.repo)
        .env("CORT_MEMORY_DIR", &f.memory)
        .env("CORT_CACHE_DIR", &f.cache)
        .env("HOME", &f.home)
        .env_remove("CORT_MEMORY_PROJECT")
        .env_remove("CLAUDECAT_MEMORY_PROJECT")
        .args(["role", "renew", "--background"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output.status);
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).trim().is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A session a hook would refuse (control characters) is still silent and exit 0.
    let output = Command::new(env!("CARGO_BIN_EXE_cort"))
        .current_dir(&f.repo)
        .env("CORT_MEMORY_DIR", &f.memory)
        .env("CORT_CACHE_DIR", &f.cache)
        .env("HOME", &f.home)
        .args(["role", "renew", "--background", "--session", "bad\nsession"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output.status);
    assert!(String::from_utf8_lossy(&output.stdout).trim().is_empty());
    // The row is still recorded: the verb only.
    let db = fs::read(f.cache.join("usage.db")).unwrap();
    let bytes = String::from_utf8_lossy(&db);
    assert!(bytes.contains("\"verb\":\"renew\""));
    assert!(!bytes.contains("session"), "session leaked: {bytes}");
    // Without --background the same failure is an ordinary error.
    let (output, value) = f.run(&["role", "renew"]);
    assert!(!output.status.success());
    assert_eq!(value["error"], "memory_error", "{value}");
}

#[test]
fn renew_background_with_a_bad_flag_or_format_exits_zero_and_prints_nothing() {
    let f = Fixture::new();
    for args in [
        vec!["role", "renew", "--background", "--no-such-flag"],
        vec!["role", "renew", "--background", "-f", "xml"],
        vec!["role", "renew", "--background", "--harness", "nobody"],
        vec!["role", "renew", "--background", "--session"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&f.repo)
            .env("CORT_MEMORY_DIR", &f.memory)
            .env("CORT_CACHE_DIR", &f.cache)
            .env("HOME", &f.home)
            .args(&args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", output.status);
        assert!(output.stdout.is_empty(), "{args:?}: stdout not empty");
        assert!(output.stderr.is_empty(), "{args:?}: stderr not empty");
    }
    // Without --background a bad flag is still an error with a nonzero exit.
    let output = Command::new(env!("CARGO_BIN_EXE_cort"))
        .current_dir(&f.repo)
        .env("CORT_MEMORY_DIR", &f.memory)
        .env("CORT_CACHE_DIR", &f.cache)
        .env("HOME", &f.home)
        .args(["role", "renew", "--no-such-flag"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn out_of_range_bounds_and_a_robot_actor_are_refused_before_the_config() {
    let f = Fixture::new();
    for (flag, value, prefix) in [
        ("--stale-after", "0", "role_stale_after_invalid"),
        ("--stale-after", "1441", "role_stale_after_invalid"),
        ("--priority", "1000001", "role_priority_invalid"),
    ] {
        let (output, out) = f.run(&["role", "define", "dev", flag, value]);
        assert!(!output.status.success(), "{flag} {value}");
        let message = out["detail"]["message"].as_str().unwrap();
        assert!(message.starts_with(prefix), "{flag} {value}: {out}");
    }
    for args in [
        vec!["role", "unassign", "dev", "--host", "nuc", "--as", "robot"],
        vec!["role", "release", "dev", "--as", "robot"],
    ] {
        let (output, out) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(out["error"], "invalid_argument", "{args:?}: {out}");
    }
}

#[test]
fn the_as_flag_takes_agent_proposal_on_define_claim_assign_unassign_undefine_and_release() {
    // #19 §13.4: every mutating verb accepts `agent-proposal` as a clap value, so each call
    // below gets past argument parsing and stops only at the unconfigured memory database.
    let f = Fixture::new();
    for args in [
        vec!["role", "define", "dev", "--as", "agent-proposal"],
        vec!["role", "claim", "dev", "--as", "agent-proposal"],
        vec![
            "role",
            "assign",
            "dev",
            "--host",
            "nuc",
            "--as",
            "agent-proposal",
        ],
        vec![
            "role",
            "unassign",
            "dev",
            "--host",
            "nuc",
            "--as",
            "agent-proposal",
        ],
        vec!["role", "undefine", "dev", "--as", "agent-proposal"],
        vec!["role", "release", "dev", "--as", "agent-proposal"],
    ] {
        f.assert_unconfigured(&args);
    }
    // A value outside the pair is refused by clap on the two verbs that gained the flag too.
    for args in [
        vec!["role", "define", "dev", "--as", "robot"],
        vec!["role", "claim", "dev", "--as", "robot"],
    ] {
        let (output, value) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(value["error"], "invalid_argument", "{args:?}: {value}");
    }
}

#[test]
fn background_false_is_an_ordinary_argument_error_not_a_silent_background_run() {
    let f = Fixture::new();
    for arg in ["--background=false", "--background=true"] {
        let output = Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&f.repo)
            .env("CORT_MEMORY_DIR", &f.memory)
            .env("CORT_CACHE_DIR", &f.cache)
            .env("HOME", &f.home)
            .args(["role", "renew", arg])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{arg}: clap takes no value");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"], "invalid_argument", "{arg}: {value}");
        assert!(!output.stdout.is_empty(), "{arg}: the error is printed");
    }
}

#[test]
fn help_states_the_coordinator_name_rule_and_that_answers_to_is_a_role() {
    let f = Fixture::new();
    let (_, value) = f.run(&["role", "--help"]);
    let note = value["note"].as_str().unwrap();
    assert!(note.contains("named exactly `coordinator`"), "{note}");
    assert!(note.contains("--answers-to takes a role name"), "{note}");
    assert!(note.contains("not a person"), "{note}");
    assert!(value["commands"]["undefine"].as_str().is_some());
    let (_, value) = f.run(&["role", "undefine", "Bad_Name"]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("role_name_invalid"), "{value}");
}
