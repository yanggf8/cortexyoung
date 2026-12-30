//! `cort-upgrade` — diagnose an existing install, then bring it to what THIS tree requires.
//!
//! Repo-local, never installed: it runs the new tree's code, so it inherently knows what the
//! new release needs; its only question about the machine is "what's installed" (spec §1).
//! The bin sequences and prints; every decision is a function in `cort::upgrade`, tested
//! there — this file holds no logic worth unit-testing, only the order the plan fixes:
//! diagnose (unlocked) → stage (unlocked, invisible) → locks → activate → re-verify →
//! rewire → release → verdict. `--check` is step one plus the verdict, and takes
//! no lock and writes nothing by construction.

use clap::Parser;
use cort::upgrade::{
    acquire_upgrade_locks, check_hooks, check_skills, diagnose, diagnose_for_check,
    first_upgrade_note, live_generation, load_acks, prune_generations, repair_skill,
    retire_legacy_skills, run_capture_with_deadline, run_status_with_deadline, save_ack,
    skill_repair_target, unknown_acks, verdict, Component, ComponentState, DiagnoseInputs,
    LockError, UpgradeExit, RETIRE_MEASURE_CRON_ARGS,
};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "cort-upgrade",
    about = "Bring an installed cort to what this tree requires"
)]
struct Args {
    /// Diagnose only: no locks, no writes, no repair. Same exit taxonomy.
    #[arg(long)]
    check: bool,
    /// Accept one drifted component by name, this run and every later one.
    #[arg(long = "ack")]
    acks: Vec<String>,
    /// Keep my edited skills (defer their redeploy; reported DeferredByUser).
    #[arg(long = "keep-mine")]
    keep_mine: bool,
}

/// The repo this binary was built from, derived from the executable's own location
/// (`<repo>/rust/target/<profile>/cort_upgrade` → four levels up: profile, target, rust,
/// repo) and verified by the installer and the skills directory staging needs. A moved or stripped copy
/// refuses rather than guessing — measured live: a three-level climb lands on `rust/` and
/// this check is what refused it instead of staging from the wrong tree.
fn repo_root() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut cur = exe.as_path();
    for _ in 0..4 {
        cur = cur
            .parent()
            .ok_or_else(|| "executable has no parent chain".to_string())?;
    }
    let root = cur.to_path_buf();
    if root.join("install.sh").is_file() && root.join("skills").is_dir() {
        Ok(root)
    } else {
        Err(format!(
            "{} does not look like the cortexyoung tree (no install.sh, no skills)",
            root.display()
        ))
    }
}

fn manifest_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        });
    base.join("cortexyoung")
}

fn manifest_value(manifest: &Path, key: &str) -> Option<String> {
    let raw = std::fs::read_to_string(manifest).ok()?;
    raw.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}:")))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn state_word(s: &ComponentState) -> &'static str {
    match s {
        ComponentState::Current => "current",
        ComponentState::Drifted => "drifted",
        ComponentState::Unreadable => "unreadable",
        ComponentState::Absent => "absent",
        ComponentState::DeferredByUser => "deferred-by-user",
    }
}

fn next_action(c: &Component) -> &'static str {
    match c.state {
        ComponentState::Current => "",
        ComponentState::Drifted => " (rerun cort-upgrade, or --ack to accept)",
        ComponentState::Unreadable => " (inspect the named file — this never passes silently)",
        ComponentState::Absent => " (nothing to do)",
        ComponentState::DeferredByUser => " (--keep-mine; drop the flag to redeploy)",
    }
}

fn print_verdict(v: &cort::upgrade::Verdict) {
    for c in &v.components {
        let detail = if c.detail.is_empty() {
            String::new()
        } else {
            format!(" — {}", c.detail)
        };
        println!(
            "{}: {}{}{}",
            c.name,
            state_word(&c.state),
            detail,
            next_action(c)
        );
    }
}

fn fatal(msg: &str) -> ! {
    eprintln!("cort-upgrade: fatal: {msg}");
    exit(2)
}

/// One bounded status poll against the installed shim, shared by every phase.
fn status_runner(shim: &Path) -> impl Fn() -> Result<String, String> + '_ {
    move || run_status_with_deadline(shim, Duration::from_secs(10))
}

fn main() {
    let args = Args::parse();

    let install_root = manifest_dir();
    let manifest = install_root.join("manifest");
    let Some(shim) = manifest_value(&manifest, "cort_bin").map(PathBuf::from) else {
        fatal("no installation found (no cort_bin in the manifest) — run ./install.sh first");
    };
    let root = match repo_root() {
        Ok(r) => r,
        Err(e) => fatal(&e),
    };
    let new_binary = root.join("rust/target/release/cort");
    let new_tree = root.clone();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());

    let cache = cort::db::cache_dir();
    // ── Step 1: diagnose, unlocked. --check stops here. ─────────────
    let inputs = DiagnoseInputs {
        install_root: &install_root,
        new_tree: &new_tree,
        home: &home,
        keep_mine: args.keep_mine,
        new_binary: &new_binary,
    };
    let shim_ref: &Path = &shim;
    let runner = status_runner(shim_ref);
    let components = diagnose_for_check(&inputs, shim_ref, &runner);
    // --ack persists before anything is judged, after the names are validated (spec §6: the
    // next invocation already knows), and every path below — --check, steady state, final
    // verdict — judges with the SAME ack set: the store plus the command line. All or nothing:
    // one unknown name persists none, so a typo never lands in the store.
    let unknown = unknown_acks(&args.acks, &components);
    if !unknown.is_empty() {
        let mut valid: Vec<&str> = components.iter().map(|c| c.name.as_str()).collect();
        valid.sort_unstable();
        valid.dedup();
        fatal(&format!(
            "unknown --ack name(s): {}; valid component names: {}",
            unknown.join(", "),
            valid.join(", ")
        ));
    }
    for a in &args.acks {
        if let Err(e) = save_ack(&cache, a) {
            fatal(&format!("cannot persist --ack {a}: {e}"));
        }
    }
    let acks = load_acks(&cache);
    let ack_names: Vec<&str> = acks.iter().map(String::as_str).collect();
    if args.check {
        // No first-upgrade note here: --check takes no locks, so no drain ran and there is
        // nothing the note could honestly describe (Grok round).
        let v = verdict(components, &ack_names);
        print_verdict(&v);
        exit(match v.exit {
            UpgradeExit::Ok => 0,
            UpgradeExit::Partial => 1,
            UpgradeExit::Fatal => 2,
        });
    }

    // The steady state must be cheap: if the VERDICT is already Ok — everything current, or
    // only states that never fail (gone, deferred-by-user, acked drift) — there is nothing to
    // upgrade: no locks, no install.sh, exit 0. The one thing it still does is retire an owned
    // old ast-grep skill once the cort skill beside it is the tree file, which needs no lock. A Current-only
    // test here re-staged and re-locked on every --keep-mine / --ack run (Grok round).
    let probe = verdict(components.clone(), &ack_names);
    if matches!(probe.exit, UpgradeExit::Ok) {
        for notice in retire_legacy_skills(&new_tree, &home) {
            println!("{notice}");
        }
        print_verdict(&probe);
        exit(0);
    }

    // ── Step 2: stage the new generation — unlocked, invisible, validated. ──
    let install_sh = root.join("install.sh");
    let install_bin = Path::new("bash");
    let stage_owned = [
        install_sh.to_string_lossy().into_owned(),
        "--stage-only".to_string(),
    ];
    let stage_args: Vec<&str> = stage_owned.iter().map(String::as_str).collect();
    let (stage_out, _) =
        match run_capture_with_deadline(install_bin, &stage_args, Duration::from_secs(15 * 60)) {
            Ok(x) => x,
            Err(e) => fatal(&format!("staging failed: {e}")),
        };
    let gen_id = stage_out.trim().to_string();
    if !gen_id.starts_with("cort-") {
        fatal(&format!(
            "staging produced no generation id (stdout: {stage_out:?})"
        ));
    }

    // ── Step 3: take both locks — 30s drain, killing nothing. ───────
    let _locks = match acquire_upgrade_locks(&cache, Duration::from_secs(30)) {
        Ok(l) => l,
        Err(e @ (LockError::DrainTimeout | LockError::AdmissionBusy)) => {
            fatal(&format!(
                "cannot take the upgrade locks ({e:?}): a worker is mid-operation; \
                 retry when quiet"
            ));
        }
        Err(e) => fatal(&format!("cannot take the upgrade locks ({e:?})")),
    };

    // ── Step 4: activate ONLY the payload — no skills, no hooks, so Task 3's policy
    // (keep-mine, hook shape) is never pre-empted by the installer. ──
    // What is live NOW is what this activation replaces, and the symlink is the only place
    // that says so: read it before the flip, hand it to the prune after the verdict.
    let replaced = live_generation(&install_root);
    let act_owned = [
        install_sh.to_string_lossy().into_owned(),
        "--activate-only".to_string(),
        "--gen".to_string(),
        gen_id,
    ];
    let act_args: Vec<&str> = act_owned.iter().map(String::as_str).collect();
    if let Err(e) = run_capture_with_deadline(install_bin, &act_args, Duration::from_secs(5 * 60)) {
        fatal(&format!("activation failed: {e}"));
    }

    // ── Step 5: rewire, then re-verify ONCE. The verdict reads ONLY post-repair state —
    // the first draft unioned the pre-repair diagnosis with the post-repair results, so
    // three same-named Drifted snapshots rode every successful upgrade into exit 1 (Grok
    // round). The one snapshot is the final `diagnose` below; the repair actions run
    // BEFORE it so the states it reads are the landed ones (§5: every commit boundary
    // re-verifies — the last boundary is the one the exit code answers for).

    // Skills: repair only the managed-and-drifted, at the path diagnosis read — the
    // ownership decision is the stamp on disk (skill_repair_target), never detail prose,
    // and the destination honours the same skill-home overrides diagnosis does. The final
    // diagnosis re-reads the files, so the re-check IS that read — a repair is reported as
    // landed only if it shows there.
    let skills_before = check_skills(&new_tree, &home, args.keep_mine);
    for c in &skills_before {
        if let Some((src, dest)) = skill_repair_target(c, &new_tree, &home) {
            let _ = repair_skill(&src, &dest);
        }
    }
    for notice in retire_legacy_skills(&new_tree, &home) {
        println!("{notice}");
    }

    // Hooks: judge → repair → re-run status → re-judge, all inside check_hooks. Repair is
    // the product's own installer verb, aimed at the same shim. Its re-judged result is
    // the one hooks component the verdict sees.
    let shim_for_repair = shim.clone();
    let repair = move || {
        let _ = run_capture_with_deadline(
            &shim_for_repair,
            &[
                "hook-install",
                "--all",
                "--command-prefix",
                &shim_for_repair.to_string_lossy(),
            ],
            Duration::from_secs(60),
        );
    };
    let hooks = check_hooks(shim_ref, &runner, &repair);

    // Retire only cort's own legacy measurement cron entry. Best effort -- the verdict does not
    // read it; the hook kick is now the automatic collection trigger.
    if let Err(e) =
        run_capture_with_deadline(&shim, &RETIRE_MEASURE_CRON_ARGS, Duration::from_secs(60))
    {
        // Not fatal and not in the verdict, but the user must see that removal failed.
        eprintln!("warning: measure cron not removed: {e}");
    }

    // Final re-verify: ONE post-repair snapshot is the verdict's input.
    let mut components = diagnose(&inputs);
    components.push(hooks);
    if let Some(note) = first_upgrade_note(&cache) {
        // The note is appended only here — the one path that DID take the locks and run
        // the drain it describes. --check and the steady state never print it.
        components.push(note);
    }

    // ── Step 6: verdict, print, release (drop _locks), then the marker. ──
    let v = verdict(components, &ack_names);
    print_verdict(&v);

    if matches!(v.exit, UpgradeExit::Ok) {
        // Only a FULLY successful run marks itself done — the marker gates the one-time
        // partial-drain note, and a failed upgrade must not silence it.
        let _ = cort::upgrade::write_first_upgrade_marker(&cache);

        // Prune what this activation superseded, and only now: after the re-verify says the
        // new generation is healthy. Before that, the replaced generation is the way back,
        // and a prune that ran earlier could narrow the fallback of an upgrade that then
        // failed. Full path only (the steady state touches nothing and --check is
        // read-only). On stderr, so the component lines above stay the whole of stdout.
        // Housekeeping, not a component: it never changes the exit code.
        match prune_generations(&install_root, replaced.as_deref()) {
            Ok(r) => {
                if let Some(why) = &r.skipped {
                    eprintln!("generations: nothing pruned — {why}");
                } else {
                    eprintln!(
                        "generations: kept live {} + replaced {}, removed [{}]",
                        r.live.as_deref().unwrap_or("-"),
                        r.kept_previous.as_deref().unwrap_or("-"),
                        r.removed.join(", "),
                    );
                }
                for (name, cause) in &r.failed {
                    eprintln!("generations: could not remove {name}: {cause}");
                }
            }
            Err(e) => eprintln!("generations: prune failed, nothing removed: {e}"),
        }
    }
    exit(match v.exit {
        UpgradeExit::Ok => 0,
        UpgradeExit::Partial => 1,
        UpgradeExit::Fatal => 2,
    });
}
