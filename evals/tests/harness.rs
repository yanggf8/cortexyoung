//! Tests for what the harness subcommands share.

use cort_evals::tokens::estimate_tokens;
use cort_evals::which::resolve_binary;

#[test]
fn estimator_prices_cjk_as_one_token_not_a_quarter() {
    assert_eq!(estimate_tokens("abcd"), 1);
    assert_eq!(estimate_tokens("abcde"), 2);
    assert_eq!(estimate_tokens("查询使用者"), 5);
    // '查' is its own token and the space + four letters round up to two. Dividing everything by
    // 4 would price this at 2 and flatter whichever arm reads commented source.
    assert_eq!(estimate_tokens("查 abcd"), 3);
}

#[test]
fn an_absent_binary_resolves_to_nothing() {
    assert!(resolve_binary("definitely-not-a-binary-here").is_none());
}

/// The option guard is only worth anything if the *binary* behaves it. A predicate with a unit test
/// and a `main()` that never calls it is the same "verified the condition, not the effect" failure
/// that hid the skill from both agents (audit F-16, F-19).
#[test]
fn asking_for_help_exits_zero_and_names_every_subcommand() {
    let help = std::process::Command::new(env!("CARGO_BIN_EXE_cort-evals"))
        .arg("--help")
        .output()
        .expect("run cort-evals --help");
    assert!(
        help.status.success(),
        "--help must succeed, got status {:?} on stderr: {}",
        help.status,
        String::from_utf8_lossy(&help.stderr)
    );
    let out = String::from_utf8_lossy(&help.stdout);
    for sub in ["demand", "capture-gap", "recall-sql", "cost-audit", "gate"] {
        assert!(out.contains(sub), "usage text never mentions {sub}: {out}");
    }
    // The `help` word form is the same request, and the guard still refuses a real run.
    let word = std::process::Command::new(env!("CARGO_BIN_EXE_cort-evals"))
        .arg("help")
        .output()
        .expect("run cort-evals help");
    assert!(word.status.success(), "`help` must succeed too");
    let unknown = std::process::Command::new(env!("CARGO_BIN_EXE_cort-evals"))
        .args(["--frobnicate"])
        .output()
        .expect("run cort-evals --frobnicate");
    assert!(
        !unknown.status.success(),
        "an unknown option is still not a silent success"
    );
}
