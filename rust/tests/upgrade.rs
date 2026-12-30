//! cort-upgrade properties. Every fixture here is end-to-end where the property demands it:
//! real directory layouts, real symlinks, real installed-shaped files. No toy renames.

use std::fs;

// NOTE: no `use std::path::Path` here — no Task-1 test names bare `Path`, and an unused
// import trips `-D warnings`. A later task needing it adds the import exactly once, here.

/// The argv the upgrader runs through the shim removes cort's entry and nothing else. That the
/// upgrader reaches this step is the smoke test's to show (Test 23): it needs an installed machine.
#[test]
fn upgrade_retire_args_remove_only_own_cron_entry() {
    let home = tempfile::tempdir().unwrap();
    let crontab = home.path().join("crontab");
    let foreign = b"# keep this comment\n\n0 3 * * * /bin/backup --all\n";
    fs::write(&crontab, foreign).unwrap();
    let data = home.path().join("data");
    let memory = home.path().join("memory");
    let cache = home.path().join("cache");
    let cort = env!("CARGO_BIN_EXE_cort");
    let isolated = || {
        let mut cmd = std::process::Command::new(cort);
        cmd.env("HOME", home.path())
            .env("XDG_DATA_HOME", &data)
            .env("CORT_MEMORY_DIR", &memory)
            .env("CORT_CACHE_DIR", &cache)
            .env("CORT_CRONTAB_FILE", &crontab);
        cmd
    };
    let install = isolated()
        .args([
            "measure",
            "cron",
            "--install",
            "--command-prefix",
            home.path().join("cort").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(install.status.success(), "{install:?}");
    assert!(fs::read_to_string(&crontab)
        .unwrap()
        .contains("measure record"));

    assert_eq!(
        cort::upgrade::RETIRE_MEASURE_CRON_ARGS,
        ["measure", "cron", "--uninstall"]
    );
    let retire = isolated()
        .args(cort::upgrade::RETIRE_MEASURE_CRON_ARGS)
        .output()
        .unwrap();
    assert!(retire.status.success(), "{retire:?}");
    assert_eq!(fs::read(&crontab).unwrap(), foreign);
}

/// A minimal installed-shape root: manifest with cort_bin, a real shim file, a cort dir.
/// Returns ((root, home, bin) TempDirs alive, root path, home path, cort_home, bin path).
/// The TempDir triple MUST be returned whole: `home` and `bin` dirs back the paths every
/// test writes through, and dropping them deletes the fixture mid-test (first-draft defect
/// caught in review — it returned one TempDir and dropped the other two, so every path
/// dangled). Callers bind `let ((_r, _h, _b), _root, home, cort_home, bin_dir)`.
fn installed_root() -> (
    (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir),
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let cort_home = home.path().join("cortexyoung/cort");
    fs::create_dir_all(&cort_home).unwrap();
    let manifest_dir = home.path().join("cortexyoung");
    fs::write(
        manifest_dir.join("manifest"),
        format!("cort_bin:{}\n", bin.path().join("cort").display()),
    )
    .unwrap();
    fs::write(bin.path().join("cort"), "#!/bin/sh\nexit 0\n").unwrap();
    let root_p = root.path().to_path_buf();
    let home_p = home.path().to_path_buf();
    let bin_p = bin.path().to_path_buf();
    ((root, home, bin), root_p, home_p, cort_home, bin_p)
}

/// A lying shim must be caught by content, not existence. The shim is the component whose
/// "check" was pure theatre before 3b (the binary never answered for it).
#[test]
fn a_shim_that_differs_from_render_shim_is_drifted_not_current() {
    let ((_r, _h, _b), _root, home, cort_home, bin_dir) = installed_root();
    // The shim on disk carries a stale --version line; render_shim would produce something else.
    fs::write(
        bin_dir.join("cort"),
        "#!/usr/bin/env bash\nif [ \"$1\" = \"--version\" ]; then echo \"cort 0.0.9 (rust)\"; exit 0; fi\n",
    )
    .unwrap();
    let manifest = home.join("cortexyoung/manifest");
    // Point manifest cort_bin at our shim file (fixture already did), and render what THIS tree
    // would ship:
    let expected = cort::install::render_shim(&cort_home.to_string_lossy());
    let on_disk = fs::read_to_string(bin_dir.join("cort")).unwrap();
    assert_ne!(
        expected.trim_end(),
        on_disk.trim_end(),
        "fixture must be drifted"
    );
    // The diagnosis must classify the shim component Drifted. (Direct unit call: the upgrade
    // module exposes per-component checks as pub fns so tests can call one component at a time.)
    let state = cort::upgrade::check_shim(&manifest, &cort_home);
    assert!(
        matches!(state, cort::upgrade::ComponentState::Drifted),
        "a content-diverged shim is Drifted even though the file exists: {state:?}"
    );
}

/// A manifest that cannot be read is Unreadable, not Absent — the RootProbe::Unreadable
/// discipline one level up. Fixture: manifest path is a DIRECTORY, so reads fail rather than
/// return empty.
#[test]
fn an_unreadable_manifest_is_unreadable_not_absent() {
    let ((_r, _h, _b), _root, home, cort_home, _bin) = installed_root();
    let manifest = home.join("cortexyoung/manifest");
    fs::remove_file(&manifest).unwrap();
    fs::create_dir(&manifest).unwrap(); // reads now fail with EISDIR
    let state = cort::upgrade::check_shim(&manifest, &cort_home);
    assert!(
        matches!(state, cort::upgrade::ComponentState::Unreadable),
        "{state:?}"
    );
}

/// Manifest keys: the live manifest's key set diffed against the tree's authority
/// (`MANIFEST_KEYS` + `MANIFEST_LEGACY_KEYS`). Unknown keys are Drifted-with-detail, never
/// failures on their own — Task 5 decides what they do to the exit code.
#[test]
fn unknown_manifest_keys_are_drifted_with_names_not_silent() {
    let live = [
        "manifest_version",
        "cort_bin",
        "mystery_key_from_the_future",
    ];
    let c = cort::upgrade::check_manifest_keys(&live);
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    // And the detail must NAME the key: the whole point is telling the user what to look at.
    // A verdict naming "manifest" without the key sends the user grepping.
    assert!(
        c.detail.contains("mystery_key_from_the_future"),
        "detail must name the unknown key: {c:?}"
    );
}

/// usage.db schema: compare the stored `USAGE_SCHEMA_VERSION` against the tree constant.
/// Mismatch → Drifted (the recorder refuses to open it, so data collection is already degraded).
/// Unreadable file → Unreadable.
#[test]
fn usage_schema_mismatch_is_drifted() {
    let c = cort::upgrade::check_usage_schema(Some("1"), "1");
    assert_eq!(c.name, "usage_db");
    assert!(matches!(c.state, cort::upgrade::ComponentState::Current));
    let c = cort::upgrade::check_usage_schema(Some("0"), "1");
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    let c = cort::upgrade::check_usage_schema(None, "1");
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Unreadable),
        "{c:?}"
    );
}

mod locks {
    // No `use super::*`: every name here is spelled in full or comes from std — an unused
    // glob import trips `-D warnings` (measured: the first draft carried one).
    use std::time::Duration;

    /// A protected operation that started BEFORE the upgrader took admission must block the
    /// drain: the activity lock is still held shared, so the upgrader's exclusive activity
    /// attempt times out and the upgrade aborts — never kills the worker.
    #[test]
    fn a_worker_holding_activity_blocks_the_drain_and_the_upgrade_aborts() {
        let cache = tempfile::tempdir().unwrap();
        // Worker: admission(sh) -> activity(sh) -> release admission, hold activity 2.5s.
        // The closure must own its path (spawned closures are 'static) — borrow `cache`
        // directly and this fails to compile. The guard is held across the sleep: dropping
        // it early would release activity and the drain would succeed, passing for nothing.
        let worker_cache = cache.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let _guard = cort::upgrade::try_protected_entry(&worker_cache).unwrap();
            std::thread::sleep(Duration::from_millis(2500));
            "worked"
        });
        std::thread::sleep(Duration::from_millis(200)); // let the worker take both locks
        let result = cort::upgrade::acquire_upgrade_locks(cache.path(), Duration::from_millis(800));
        assert!(
            matches!(result, Err(cort::upgrade::LockError::DrainTimeout)),
            "a live worker must time the drain out: {result:?}"
        );
        assert_eq!(worker.join().unwrap(), "worked");
    }

    /// After the worker releases, the upgrader gets in. And once it holds, a NEW protected
    /// operation must stand down at admission — that is the gate closing, the reverse-notify
    /// of spec §3c.
    #[test]
    fn after_drain_the_upgrader_holds_and_new_workers_stand_down() {
        let cache = tempfile::tempdir().unwrap();
        let locks =
            cort::upgrade::acquire_upgrade_locks(cache.path(), Duration::from_secs(2)).unwrap();
        // A new worker must see admission BUSY (upgrader holds it exclusive).
        let stood_down = cort::upgrade::try_protected_entry(cache.path()).is_err();
        assert!(stood_down, "admission exclusive must turn new workers away");
        drop(locks);
        // After release, a worker gets in again -- within a bound, not on the first try. A
        // sibling test in this binary spawning a child (`a_killed_holder_releases_the_locks`,
        // the cli-style tests) forks with our just-dropped flock fds; until that child execs and
        // CLOEXEC closes them, the lock is still held. 1 in 10 parallel runs hit that window,
        // 0 in 10 with --test-threads=1. A worker that stands down there is the designed
        // behaviour; what this test claims is that release lets workers back in.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match cort::upgrade::try_protected_entry(cache.path()) {
                Ok(_guard) => break,
                Err(e) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "release must let workers back in: {e:?}"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    /// A worker arriving MID-DRAIN stands down at admission instead of joining activity.
    /// Without the admission acquisition in `try_protected_entry`, the newcomer takes activity
    /// shared and every arrival extends the drain — the upgrade still aborts safely, but
    /// liveness dies under load, and no other test observes the admission half of the worker
    /// protocol at all. Fixture: worker A holds activity (2s); the upgrader starts a drain
    /// (10s deadline) in a second thread; worker B arrives 200ms later and must get
    /// AdmissionBusy, while the drain still completes once A exits.
    #[test]
    fn a_worker_arriving_mid_drain_stands_down_at_admission() {
        let cache = tempfile::tempdir().unwrap();
        let a_cache = cache.path().to_path_buf();
        let worker_a = std::thread::spawn(move || {
            let _guard = cort::upgrade::try_protected_entry(&a_cache).unwrap();
            std::thread::sleep(Duration::from_millis(2000));
        });
        std::thread::sleep(Duration::from_millis(200)); // A holds activity
        let d_cache = cache.path().to_path_buf();
        let drain = std::thread::spawn(move || {
            cort::upgrade::acquire_upgrade_locks(&d_cache, Duration::from_secs(10))
        });
        std::thread::sleep(Duration::from_millis(200)); // upgrader holds admission exclusive
        let b_result = cort::upgrade::try_protected_entry(cache.path());
        assert!(
            matches!(b_result, Err(cort::upgrade::LockError::AdmissionBusy)),
            "a mid-drain arrival must stand down at the gate, not join activity: {b_result:?}"
        );
        let locks = drain.join().unwrap().expect("drain completes once A exits");
        drop(locks);
        worker_a.join().unwrap();
    }

    /// Crash safety is the OS's job: if the holder's pid dies, the kernel drops the flock and
    /// the next acquirer gets in. Fixture: fork-style — spawn a child that takes the locks and
    /// is SIGKILLed; the parent must acquire within the timeout rather than seeing a stale
    /// lock. (This is the test spec §7 names: not "expired lease + dead pid", which any
    /// TTL-less impl passes — but an actual process death.)
    #[test]
    fn a_killed_holder_releases_the_locks() {
        if std::env::args().any(|a| a == "lock_holder_child") {
            return; // child re-entry: the child fn below does the holding
        }
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("lock_holder_child")
            .env("UPGRADE_TEST_CACHE", &cache_path)
            .spawn()
            .expect("spawn holder child");
        // Readiness handshake, bounded: poll for the sentinel the child writes AFTER acquiring.
        // Killing before it holds anything would pass against code that never locks.
        let sentinel = cache_path.join(".holder-ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !sentinel.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "holder child never acquired the locks"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let got = cort::upgrade::acquire_upgrade_locks(&cache_path, Duration::from_secs(2));
        assert!(
            got.is_ok(),
            "kernel must release flocks on process death: {got:?}"
        );
    }
}

/// Child side of the killed-holder test. Runs ONLY when argv contains "lock_holder_child";
/// otherwise returns immediately. NOTE: this fn lives at the TOP level of the test crate,
/// outside `mod locks` — `Duration` is NOT imported here, so every duration uses the full
/// `std::time::Duration` path.
#[test]
fn lock_holder_child() {
    if !std::env::args().any(|a| a == "lock_holder_child") {
        return; // real test run: no-op
    }
    let cache = std::env::var("UPGRADE_TEST_CACHE").unwrap();
    let _locks = cort::upgrade::acquire_upgrade_locks(
        std::path::Path::new(&cache),
        std::time::Duration::from_secs(60),
    )
    .unwrap();
    // Signal AFTER acquiring: the parent must not kill us before we hold anything, or the
    // test proves nothing (a kill before acquisition passes against code that never locks).
    std::fs::write(std::path::Path::new(&cache).join(".holder-ready"), b"held").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60)); // parent will kill us
}

// ── Task 3: skills — content-diffed, not stamp-checked ─────────────

/// Build one diverged-managed-skill fixture: the new tree says "new body", the deployed file
/// says "old body", and the stamp beside the deployed file is VALID for the old body — the
/// exact state the pre-3b check read as "managed, fine" (spec §2 row 4's named defect).
fn diverged_skill_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let new_tree = tempfile::tempdir().unwrap();
    let skill_dir = new_tree.path().join("skills/cort");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: ast-grep\n---\nnew body\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let dest = home.path().join(".claude/skills/cort/SKILL.md");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let old_body = "---\nname: ast-grep\n---\nold body\n";
    fs::write(&dest, old_body).unwrap();
    (new_tree, home, dest, skill_dir.join("SKILL.md"))
}

/// A stamp for the old body, exactly the bytes install.sh's ensure_skill_stamp writes.
fn stamp_for(body: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "managed by cortexyoung install.sh\nskill_sha256:{}\n",
        cort::db::hex_lower(&Sha256::digest(body))
    )
}

#[test]
fn legacy_skill_migration_respects_the_recorded_hash() {
    let tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let source = tree.path().join("skills/cort/SKILL.md");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"new skill\n").unwrap();
    let new = home.path().join(".claude/skills/cort/SKILL.md");
    let paths = [("skill_cort", source, new.clone())];
    let old = home.path().join(".claude/skills/ast-grep/SKILL.md");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    let body = b"---\nname: ast-grep\n---\nold\n";
    fs::write(&old, body).unwrap();
    let stamp = old.parent().unwrap().join(".cortexyoung-managed");
    fs::write(&stamp, stamp_for(body)).unwrap();
    let notices = cort::upgrade::retire_legacy_skills_at(&paths);
    assert!(notices[0].contains("new cort skill missing"));
    assert!(old.exists());
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    fs::write(&new, b"different\n").unwrap();
    let notices = cort::upgrade::retire_legacy_skills_at(&paths);
    assert!(notices[0].contains("new cort skill missing or different"));
    assert!(old.exists());
    fs::write(&new, b"new skill\n").unwrap();
    fs::write(&old, b"user edit\n").unwrap();
    assert!(cort::upgrade::retire_legacy_skills_at(&paths)[0].contains("unowned or modified"));
    assert!(old.exists());
    fs::write(&old, body).unwrap();
    assert!(cort::upgrade::retire_legacy_skills_at(&paths)[0].contains("removed"));
    assert!(!old.exists());
    assert!(!stamp.exists());
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, body).unwrap();
    assert!(cort::upgrade::retire_legacy_skills_at(&paths)[0].contains("unowned or modified"));
    assert!(old.exists());
}

#[test]
fn upgrade_repairs_missing_skill_only_for_owned_rename() {
    let tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let source = tree.path().join("skills/cort/SKILL.md");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"---\nname: cort\n---\nnew\n").unwrap();
    let dest = home.path().join(".claude/skills/cort/SKILL.md");
    let codex = home.path().join(".codex/skills/cort/SKILL.md");
    let comps = cort::upgrade::check_skills_at(tree.path(), &dest, &codex, false);
    let component = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    assert!(matches!(
        component.state,
        cort::upgrade::ComponentState::Drifted
    ));
    let paths = [("skill_cort", source.clone(), dest.clone())];
    assert!(cort::upgrade::skill_repair_target_at(component, &paths).is_none());
    let old = home.path().join(".claude/skills/ast-grep/SKILL.md");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    let old_body = b"old skill\n";
    fs::write(&old, old_body).unwrap();
    fs::write(
        old.parent().unwrap().join(".cortexyoung-managed"),
        stamp_for(old_body),
    )
    .unwrap();
    let (_, target) = cort::upgrade::skill_repair_target_at(component, &paths)
        .expect("owned old skill permits rename migration");
    assert_eq!(target, dest);
    cort::upgrade::repair_skill(&source, &target).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), fs::read(&source).unwrap());
    fs::remove_file(dest.parent().unwrap().join(".cortexyoung-managed")).unwrap();
    fs::write(&dest, b"user skill\n").unwrap();
    assert!(cort::upgrade::skill_repair_target_at(component, &paths).is_none());
}

/// A managed skill whose content diverged from the new tree is Drifted — NOT Current, which is
/// what the old stamp-ownership check answered.
#[test]
fn a_diverged_managed_skill_is_drifted_even_with_a_valid_stamp() {
    let (new_tree, home, dest, source) = diverged_skill_fixture();
    let old_body = b"---\nname: ast-grep\n---\nold body\n";
    fs::write(
        dest.parent().unwrap().join(".cortexyoung-managed"),
        stamp_for(old_body),
    )
    .unwrap();

    // Call `_at` with explicit dests, NOT the env-reading wrapper: `set_var` inside parallel
    // tests is unsound, and a dev machine with CLAUDE_SKILL_HOME set would redirect the
    // wrapper elsewhere. The wrapper's env mirroring is review-verified, not test-pinned.
    let (ast, cx, _km) = {
        let cx = home.path().join(".codex/skills/cort/SKILL.md");
        (dest.clone(), cx, ())
    };
    let comps = cort::upgrade::check_skills_at(new_tree.path(), &ast, &cx, false);
    let ast_c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    assert!(
        matches!(ast_c.state, cort::upgrade::ComponentState::Drifted),
        "{ast_c:?}"
    );
    assert_eq!(
        source.to_string_lossy(),
        new_tree
            .path()
            .join("skills/cort/SKILL.md")
            .to_string_lossy()
    );
}

/// keep-mine=true turns the same divergence into DeferredByUser, and the file is untouched —
/// "repair" must never overwrite a user's edit silently.
#[test]
fn keep_mine_leaves_a_diverged_skill_alone() {
    let (new_tree, home, dest, _source) = diverged_skill_fixture();
    let old_body = b"---\nname: ast-grep\n---\nold body\n";
    fs::write(
        dest.parent().unwrap().join(".cortexyoung-managed"),
        stamp_for(old_body),
    )
    .unwrap();
    let cx = home.path().join(".codex/skills/cort/SKILL.md");
    let comps = cort::upgrade::check_skills_at(new_tree.path(), &dest, &cx, true);
    let ast_c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    assert!(
        matches!(ast_c.state, cort::upgrade::ComponentState::DeferredByUser),
        "{ast_c:?}"
    );
    assert_eq!(
        fs::read_to_string(&dest).unwrap(),
        "---\nname: ast-grep\n---\nold body\n",
        "keep-mine must not touch bytes"
    );
}

/// keep-mine=false does NOT repair inside the check — checks never write (the `--check` mode
/// runs diagnosis only). Repair is a separate `repair_skill` step; this test pins the sequence
/// Task 5 runs: check (Drifted) → repair → re-check (Current, bytes == new tree).
#[test]
fn repair_redeploys_skill_then_recheck_says_current() {
    let (new_tree, home, dest, source) = diverged_skill_fixture();
    let cx = home.path().join(".codex/skills/cort/SKILL.md");
    let at =
        |keep_mine: bool| cort::upgrade::check_skills_at(new_tree.path(), &dest, &cx, keep_mine);
    let ast_c = at(false)
        .into_iter()
        .find(|c| c.name == "skill_cort")
        .unwrap();
    assert!(
        matches!(ast_c.state, cort::upgrade::ComponentState::Drifted),
        "{ast_c:?}"
    );
    cort::upgrade::repair_skill(&source, &dest).unwrap();
    assert_eq!(
        fs::read_to_string(&dest).unwrap(),
        "---\nname: ast-grep\n---\nnew body\n",
        "repair writes the new bytes"
    );
    // The re-check must read the STAMP too: an old stamp beside new bytes is cosmetic, but a
    // repair that forgot the stamp would leave the file unmanaged — the next hand-edit would
    // be an unmanaged collision instead of a kept-mine.
    let stamp = fs::read_to_string(dest.parent().unwrap().join(".cortexyoung-managed")).unwrap();
    assert!(
        stamp.contains("skill_sha256:"),
        "repair claims the new bytes: {stamp}"
    );
    let ast_c = at(false)
        .into_iter()
        .find(|c| c.name == "skill_cort")
        .unwrap();
    assert!(
        matches!(ast_c.state, cort::upgrade::ComponentState::Current),
        "{ast_c:?}"
    );
}

/// An absent skill source is Absent — a release may legitimately drop a skill; that is not a
/// failure and never a repair target.
#[test]
fn an_absent_skill_source_is_absent_not_a_failure() {
    let empty_tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dest = home.path().join(".claude/skills/cort/SKILL.md");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, "---\nname: ast-grep\n---\nsome old body\n").unwrap();
    let cx = home.path().join(".codex/skills/cort/SKILL.md");
    let comps = cort::upgrade::check_skills_at(empty_tree.path(), &dest, &cx, false);
    let ast_c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    assert!(
        matches!(ast_c.state, cort::upgrade::ComponentState::Absent),
        "{ast_c:?}"
    );
}

// ── Task 3: hooks — expected-shape comparison, repair re-verified ──

/// Wired rows produced by the crate's OWN installers into per-dialect temp files, in the
/// exact TSV shape `hook-install --all --status --lean` emits (harness, event, outcome,
/// settings, detail, command). Building fixtures with anything else would test judge_hooks
/// against a fantasy of what install_hook writes.
fn wired_fixture(dir: &std::path::Path, shim: &std::path::Path) -> String {
    let json_path = dir.join("settings.json");
    let toml_path = dir.join("codex.toml");
    let kimi_path = dir.join("kimi.toml");
    for harness in cort::settings::HOOK_HARNESSES {
        for &event in cort::settings::events_for(harness) {
            let command = format!(
                "{} {} --harness {}",
                shim.display(),
                event.subcommand(),
                harness
            );
            // Three dialects, three Result types — assert is_ok per arm rather than unifying.
            let ok = match harness {
                "claude-code" => cort::settings::install_hook(&json_path, &command, event).is_ok(),
                "codex" => cort::settings_toml::install_hook(&toml_path, &command, event).is_ok(),
                "kimi-code" => {
                    cort::settings_kimi::install_hook(&kimi_path, &command, event).is_ok()
                }
                other => unreachable!("unknown harness fixture {other}"),
            };
            assert!(ok, "fixture install failed for {harness}/{event:?}");
        }
    }
    let mut rows = Vec::new();
    for harness in cort::settings::HOOK_HARNESSES {
        for &event in cort::settings::events_for(harness) {
            let (settings, command) = match harness {
                "claude-code" => (
                    json_path.clone(),
                    cort::settings::installed_command(&json_path, event).unwrap(),
                ),
                "codex" => (
                    toml_path.clone(),
                    cort::settings_toml::installed_command(&toml_path, event).unwrap(),
                ),
                _ => (
                    kimi_path.clone(),
                    cort::settings_kimi::installed_command(&kimi_path, event).unwrap(),
                ),
            };
            rows.push(format!(
                "{}\t{}\twired\t{}\t-\t{}",
                harness,
                event.flag_name(),
                settings.display(),
                command
            ));
        }
    }
    let mut tsv = rows.join("\n");
    tsv.push('\n');
    tsv
}

/// Hook repair is re-verified after repair, not assumed. `run_status` is injected (same seam
/// style as the `repair` callback): the tests never spawn subprocesses — Task 5 passes the
/// real `<bin> hook-install --all --status --lean` runner with its deadline; the tests pass
/// fakes.
#[test]
fn hook_repair_is_followed_by_reverification() {
    use std::cell::Cell;
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let drifted_row = format!("{} hook-suggest --harness codex", shim.display());
    let bad = good.replace(&drifted_row, "/foreign hook-suggest --harness codex");
    assert_ne!(good, bad, "fixture must be drifted");
    let repaired = Cell::new(false);
    let calls = Cell::new(0);
    let run_status = || {
        calls.set(calls.get() + 1);
        Ok(if repaired.get() {
            good.clone()
        } else {
            bad.clone()
        })
    };
    let repair = || repaired.set(true);
    let c = cort::upgrade::check_hooks(&shim, &run_status, &repair);
    // Current ONLY because the second status agreed; one repair; exactly two status calls.
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Current),
        "{c:?}"
    );
    assert_eq!(calls.get(), 2);
    assert!(repaired.get());
}

/// A repair that does not take must stay Drifted — returning Current after invoking repair
/// WITHOUT re-running status would pass the test above while proving nothing.
#[test]
fn a_noop_hook_repair_stays_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let bad = good.replace(
        &format!("{} hook-suggest --harness codex", shim.display()),
        "/foreign hook-suggest --harness codex",
    );
    let c = cort::upgrade::check_hooks(&shim, &|| Ok(bad.clone()), &|| {});
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    assert!(
        c.detail.contains("codex"),
        "detail names the offending row: {c:?}"
    );
}

/// Clean status never calls repair: a check that "repairs" unconditionally would redeploy on
/// every upgrade run, churning backups and trust stamps for nothing. (The missing-row case —
/// five rows present and matching, one target absent — is Drifted WITH repair called: the fix
/// for an absent row is installing it. Both directions pinned, neither collapsible.)
#[test]
fn clean_hook_status_never_calls_repair() {
    use std::cell::Cell;
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let called = Cell::new(false);
    let c = cort::upgrade::check_hooks(&shim, &|| Ok(good.clone()), &|| called.set(true));
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Current),
        "{c:?}"
    );
    assert!(!called.get(), "matching status must not trigger a repair");
}

/// A missing row is Drifted, not silently ok: judging only returned rows would pass a settings
/// file that lost an event. (Rows are complete BY CONSTRUCTION today — hook_install_all always
/// emits all six — so this test pins the set comparison, not a case anyone has seen.)
#[test]
fn a_missing_hook_row_is_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let one_row: String = good.lines().next().unwrap().to_string() + "\n";
    let c = cort::upgrade::check_hooks(&shim, &|| Ok(one_row.clone()), &|| {});
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    assert!(c.detail.contains("missing"), "{c:?}");
}

#[test]
fn missing_only_claude_session_entry_is_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let without_session = good
        .lines()
        .filter(|line| !line.starts_with("claude-code\tsession\t"))
        .collect::<Vec<_>>()
        .join("\n");
    let c = cort::upgrade::judge_hooks(&shim, &without_session);
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    assert!(c.detail.contains("claude-code/session"), "{c:?}");
}

#[test]
fn missing_only_codex_session_entry_is_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let without_session = good
        .lines()
        .filter(|line| !line.starts_with("codex\tsession\t"))
        .collect::<Vec<_>>()
        .join("\n");
    let c = cort::upgrade::judge_hooks(&shim, &without_session);
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    assert!(c.detail.contains("codex/session"), "{c:?}");
}

/// A correct command with an obsolete matcher still passes `--status` — the exact false-pass
/// CLAUDE.md §12-13 records (a matcher-only rewrite left the command byte-identical). The
/// shape check exists for this row and only this row proves it.
#[test]
fn a_matcher_rewrite_with_identical_command_is_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("cort");
    let good = wired_fixture(dir.path(), &shim);
    let json_path = dir.path().join("settings.json");
    let on_disk = fs::read_to_string(&json_path).unwrap();
    // serde_json pretty-prints with `": "` — the closing quote keeps the rewrite off the
    // refresh rows (`"Bash|Edit|..."` does not contain `"Bash"` with a quote after Bash).
    let rewritten = on_disk
        .replace(r#""matcher": "Bash""#, r#""matcher": "exec_command""#)
        .replace(r#""matcher":"Bash""#, r#""matcher":"exec_command""#);
    assert_ne!(on_disk, rewritten, "fixture rewrite must change the file");
    fs::write(&json_path, rewritten).unwrap();
    let c = cort::upgrade::judge_hooks(&shim, &good);
    assert!(
        matches!(c.state, cort::upgrade::ComponentState::Drifted),
        "{c:?}"
    );
    assert!(
        c.detail.contains("shape"),
        "detail names the shape drift: {c:?}"
    );
}

// Env isolation: the skill-home overrides are process-global, so the tests that set them
// serialize on a lock (a `set_var` without it flakes under parallel threads).

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_vars(pairs: &[(&str, Option<&str>)], f: impl FnOnce()) {
    let _g = env_guard();
    let prev: Vec<(String, Option<String>)> = pairs
        .iter()
        .map(|(k, _)| ((*k).to_string(), std::env::var(k).ok()))
        .collect();
    unsafe {
        for (k, val) in pairs {
            match val {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    unsafe {
        for (k, old) in prev {
            match old {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// ── Task 5: the binary's library half — verdict, acks, marker, deadline, check path ──

fn comp(name: &str, state: cort::upgrade::ComponentState) -> cort::upgrade::Component {
    cort::upgrade::Component {
        name: name.to_string(),
        state,
        detail: "x".into(),
    }
}

/// The exit taxonomy is the spec §6 contract. A Drifted component is Partial (1), not Ok and
/// not Fatal — Fatal is reserved for "cannot proceed safely".
#[test]
fn drifted_components_are_partial_never_fatal() {
    let comps = vec![
        comp("shim", cort::upgrade::ComponentState::Drifted),
        comp("skill_cort", cort::upgrade::ComponentState::Current),
    ];
    let v = cort::upgrade::verdict(comps.clone(), &[]);
    assert!(matches!(v.exit, cort::upgrade::UpgradeExit::Partial));
    // An acked drift becomes info: still printed (visibility), but not a failure.
    let v = cort::upgrade::verdict(comps, &["shim"]);
    assert!(
        matches!(v.exit, cort::upgrade::UpgradeExit::Ok),
        "acked drift must not fail the verdict"
    );
}

/// Absent is NOT a failure: a machine with no usage.db yet has nothing to repair.
#[test]
fn an_absent_component_does_not_fail_the_verdict() {
    let comps = vec![comp("usage_db", cort::upgrade::ComponentState::Absent)];
    let v = cort::upgrade::verdict(comps, &[]);
    assert!(matches!(v.exit, cort::upgrade::UpgradeExit::Ok));
}

/// Unreadable DOES count against the verdict (spec §6: unreadable never passes) — but as
/// Partial, not Fatal.
#[test]
fn unreadable_counts_as_partial() {
    let comps = vec![comp("usage_db", cort::upgrade::ComponentState::Unreadable)];
    let v = cort::upgrade::verdict(comps, &[]);
    assert!(matches!(v.exit, cort::upgrade::UpgradeExit::Partial));
}

/// Ack persistence (spec §6: "該元件之後降為資訊列" — *afterwards*). `--ack shim` must work
/// on the NEXT invocation too, not just the current call. The store file is
/// `<cache>/.upgrade-acks`, one name per line — beside the lock files, never in the manifest
/// (manifest keys belong to install.sh) and never in usage.db (different owner).
#[test]
fn an_ack_survives_to_the_next_invocation() {
    let cache = tempfile::tempdir().unwrap();
    assert!(
        cort::upgrade::load_acks(cache.path()).is_empty(),
        "fresh cache acks nothing"
    );
    cort::upgrade::save_ack(cache.path(), "shim").unwrap();
    cort::upgrade::save_ack(cache.path(), "shim").unwrap(); // idempotent
    let acks = cort::upgrade::load_acks(cache.path());
    assert_eq!(acks, vec!["shim".to_string()]);
    let comps = vec![comp("shim", cort::upgrade::ComponentState::Drifted)];
    let borrowed: Vec<&str> = acks.iter().map(String::as_str).collect();
    let v = cort::upgrade::verdict(comps, &borrowed);
    assert!(
        matches!(v.exit, cort::upgrade::UpgradeExit::Ok),
        "a persisted ack quiets the next run"
    );
    // Corrupt ack store reads as EMPTY, never as a pass and never as a crash: an unreadable
    // memory must not silence real drift.
    fs::write(
        cache.path().join(".upgrade-acks"),
        b"\xff\xfe garbage \x00\n",
    )
    .unwrap();
    assert!(cort::upgrade::load_acks(cache.path()).is_empty());
}

/// First-upgrade detection (Task 2's marker): no marker → the verdict gains a
/// `partial_drain_first_upgrade` info component naming the WAL-reader risk; marker present →
/// no such component. The drain still ran bounded either way — the marker records only that
/// *this* upgrade cannot prove exclusion of pre-lock binaries (spec §3b option A).
#[test]
fn the_first_upgrade_labels_partial_drain() {
    let cache = tempfile::tempdir().unwrap();
    let note = cort::upgrade::first_upgrade_note(cache.path()).unwrap();
    assert!(
        note.detail.contains("WAL"),
        "the risk must be named, not implied: {note:?}"
    );
    cort::upgrade::write_first_upgrade_marker(cache.path()).unwrap();
    assert!(cort::upgrade::first_upgrade_note(cache.path()).is_none());
}

/// The subprocess runner has a deadline: against a binary that sleeps 30s it returns Err
/// within 2s, not after the sleep. The plan's draft aimed this at `run_status_with_deadline`
/// with `/bin/sleep` "ignoring its argv" — measured false: `sleep hook-install` exits 1
/// immediately, so the old shape passed in 0.00s with no deadline in play at all (the
/// nonzero exit produced the Err, not the timeout). The deadline lives in
/// `run_capture_with_deadline`, so that is what gets the genuinely-hanging fixture:
/// `/bin/sleep 30` really does hang.
#[test]
fn a_hanging_status_subprocess_hits_the_deadline() {
    let start = std::time::Instant::now();
    let r = cort::upgrade::run_capture_with_deadline(
        std::path::Path::new("/bin/sleep"),
        &["30"],
        std::time::Duration::from_secs(2),
    );
    assert!(r.is_err(), "a 30s sleep must not survive a 2s deadline");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "deadline, not patience: {:?}",
        start.elapsed()
    );
}

/// `--check` never repairs, even when drifted — by CONSTRUCTION: `diagnose_for_check` takes
/// no repair callback, so there is nothing to call. What the test pins is the other half of
/// that property: a check that cannot repair must still REPORT (a blind check is worse than
/// none — it would print Current over drift).
#[test]
fn check_mode_reports_drift_it_cannot_repair() {
    let bad =
        "claude-code\tpre\twired\t/s\ttrusted=true\t/foreign hook-suggest --harness claude-code\n";
    let install_root = tempfile::tempdir().unwrap();
    let comps = cort::upgrade::diagnose_for_check(
        &cort::upgrade::DiagnoseInputs {
            install_root: install_root.path(),
            new_tree: install_root.path(),
            home: install_root.path(),
            keep_mine: false,
            new_binary: &install_root.path().join("nonexistent-new-binary"),
        },
        std::path::Path::new("/shim"),
        &|| Ok(bad.to_string()),
    );
    assert!(comps
        .iter()
        .any(|c| c.name == "hooks" && matches!(c.state, cort::upgrade::ComponentState::Drifted)));
}

/// `--check` completes while an upgrade holds the locks exclusive (diagnosis takes no locks
/// by construction). Passes trivially today — it pins the property against a future edit
/// that adds locking to the diagnose path, which would wedge every --check behind a drain.
#[test]
fn check_mode_completes_while_an_upgrade_holds_the_locks() {
    let cache = tempfile::tempdir().unwrap();
    let locks =
        cort::upgrade::acquire_upgrade_locks(cache.path(), std::time::Duration::from_secs(5))
            .unwrap();
    let install_root = tempfile::tempdir().unwrap();
    let comps = cort::upgrade::diagnose_for_check(
        &cort::upgrade::DiagnoseInputs {
            install_root: install_root.path(),
            new_tree: install_root.path(),
            home: install_root.path(),
            keep_mine: false,
            new_binary: &install_root.path().join("nonexistent-new-binary"),
        },
        std::path::Path::new("/shim"),
        &|| Ok(String::new()),
    );
    assert!(!comps.is_empty());
    drop(locks);
}

// ── Codex review round: repair targets the OWNED skill at the path diagnosis looked ──

/// An unmanaged divergence is install.sh --force's decision, never an upgrade's. The first
/// draft decided this from detail prose — `contains("managed")` also matches "unmanaged", so
/// a user's own diverged, unstamped skill would be overwritten AND claimed by a stamp. The
/// decision reads the stamp on disk now.
#[test]
fn an_unmanaged_diverged_skill_has_no_repair_target() {
    let tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(tree.path().join("skills/cort")).unwrap();
    fs::write(tree.path().join("skills/cort/SKILL.md"), "new bytes\n").unwrap();
    let dest = home.path().join(".claude/skills/cort/SKILL.md");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, "the user's own diverged skill\n").unwrap();
    // No stamp: unmanaged.
    let comps = cort::upgrade::check_skills_at(tree.path(), &dest, &dest, false);
    let c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    assert!(matches!(c.state, cort::upgrade::ComponentState::Drifted));
    assert!(
        cort::upgrade::skill_repair_target(c, tree.path(), home.path()).is_none(),
        "unmanaged drift is --force's decision, not an upgrade's: {c:?}"
    );
}

/// A managed drifted skill repairs at the exact destination diagnosis read — same source,
/// same dest.
#[test]
fn a_managed_diverged_skill_repairs_at_the_destination_diagnosis_read() {
    let tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(tree.path().join("skills/cort")).unwrap();
    fs::write(tree.path().join("skills/cort/SKILL.md"), "new bytes\n").unwrap();
    // The destination comes from `skill_paths`, not from a literal: this test used to name the
    // xgrep skill precisely because that one had no env override, and it was retired on
    // 2026-09-10. Every skill left honours CLAUDE_SKILL_HOME / CODEX_HOME, so a hard-coded
    // `home/.claude/...` here would fail on a dev machine that sets either. Asking the same
    // function repair asks keeps the test env-agnostic and pins the stronger property anyway:
    // repair writes where diagnosis looked, whatever the env resolved to.
    let (_, _, dest) = cort::upgrade::skill_paths(tree.path(), home.path())
        .into_iter()
        .find(|(n, _, _)| *n == "skill_cort")
        .expect("ast-grep skill is in the path table");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, "old managed bytes\n").unwrap();
    fs::write(dest.parent().unwrap().join(".cortexyoung-managed"), b"").unwrap();
    let comps = cort::upgrade::check_skills_at(tree.path(), &dest, &dest, false);
    let c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
    let (src, got_dest) = cort::upgrade::skill_repair_target(c, tree.path(), home.path())
        .expect("managed drift IS repairable");
    assert_eq!(src, tree.path().join("skills/cort/SKILL.md"));
    assert_eq!(got_dest, dest);
}

/// Repair must write where diagnosis looked: check_skills honours CLAUDE_SKILL_HOME and
/// CODEX_HOME; a repair hard-coding the default home would miss the real (overridden) copy —
/// and could overwrite an unrelated file at the default path (Codex round).
#[test]
fn skill_repair_honours_the_skill_home_overrides() {
    let tree = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let claude_skill_home = tempfile::tempdir().unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    fs::create_dir_all(tree.path().join("skills/cort")).unwrap();
    fs::write(tree.path().join("skills/cort/SKILL.md"), "new bytes\n").unwrap();
    let overridden = claude_skill_home.path().join("skills/cort/SKILL.md");
    fs::create_dir_all(overridden.parent().unwrap()).unwrap();
    fs::write(&overridden, "old managed bytes\n").unwrap();
    fs::write(
        overridden.parent().unwrap().join(".cortexyoung-managed"),
        b"",
    )
    .unwrap();
    with_vars(
        &[
            (
                "CLAUDE_SKILL_HOME",
                Some(claude_skill_home.path().to_str().unwrap()),
            ),
            ("CODEX_HOME", Some(codex_home.path().to_str().unwrap())),
        ],
        || {
            let comps = cort::upgrade::check_skills(tree.path(), home.path(), false);
            let c = comps.iter().find(|c| c.name == "skill_cort").unwrap();
            assert!(
                matches!(c.state, cort::upgrade::ComponentState::Drifted),
                "diagnosis reads the overridden home: {c:?}"
            );
            let (_src, dest) = cort::upgrade::skill_repair_target(c, tree.path(), home.path())
                .expect("the overridden copy is managed and drifted");
            assert_eq!(
                dest, overridden,
                "repair must target the overridden path diagnosis read"
            );
        },
    );
}

// ── binary content: the component that notices when the PAYLOAD CODE changed ──

/// Hook copy lives in the cort binary, not in the shim. Without this component a
/// code-only change (copy, judgement, bugfix) produced a new tree binary while diagnose read
/// every other component Current and exited 0 - the new copy could never reach the machine
/// (found deploying the P2/P4 hook copy: generation did not flip, installed and tree binaries
/// hashed differently, and the upgrade declared everything current).
#[test]
fn a_binary_content_drift_is_drifted_even_when_the_shim_matches() {
    use cort::upgrade::{ComponentState, DiagnoseInputs};
    let ((_r, _h, _b), _root, home, cort_home, _bin) = installed_root();
    let install_root = home.join("cortexyoung");
    fs::write(cort_home.join("cort"), "#!/bin/sh\nold payload\n").unwrap();
    let new_bin = tempfile::tempdir().unwrap();
    fs::write(new_bin.path().join("cort"), "#!/bin/sh\nnew payload\n").unwrap();
    let comps = cort::upgrade::diagnose(&DiagnoseInputs {
        install_root: &install_root,
        new_tree: &_root,
        home: &home,
        keep_mine: false,
        new_binary: new_bin.path().join("cort").as_path(),
    });
    let b = comps.iter().find(|c| c.name == "binary").unwrap();
    assert!(
        matches!(b.state, ComponentState::Drifted),
        "different binary bytes must be Drifted: {b:?}"
    );
    assert!(b.detail.contains("installed"), "{b:?}");
}

/// The mirror: identical bytes read Current, so the steady state keeps its right to do
/// nothing.
#[test]
fn an_identical_binary_is_current() {
    use cort::upgrade::{ComponentState, DiagnoseInputs};
    let ((_r, _h, _b), _root, home, cort_home, _bin) = installed_root();
    let install_root = home.join("cortexyoung");
    fs::write(cort_home.join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    let new_bin = tempfile::tempdir().unwrap();
    fs::write(new_bin.path().join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    let comps = cort::upgrade::diagnose(&DiagnoseInputs {
        install_root: &install_root,
        new_tree: &_root,
        home: &home,
        keep_mine: false,
        new_binary: new_bin.path().join("cort").as_path(),
    });
    let b = comps.iter().find(|c| c.name == "binary").unwrap();
    assert!(matches!(b.state, ComponentState::Current), "{b:?}");
}

/// The false Current that motivated the staleness half: identical bytes prove nothing when
/// the `new_binary` predates the sources it claims to represent — it is the previous build
/// sitting in the target dir, and against an install OF that same previous build it hashes
/// equal (found live 2026-09-12: diagnose ran while `rust/target/release/cort` was the
/// installed build itself, the tree had moved, and everything read current). The content
/// comparison only means something when the new side is newer than the sources that
/// produced it. Fixture ordering is the only clock a test gets: sources are written after
/// the binary, so the staleness is real.
#[test]
fn a_new_binary_older_than_its_sources_is_drifted_even_when_bytes_match_the_install() {
    use cort::upgrade::{ComponentState, DiagnoseInputs};
    let ((_r, _h, _b), _root, home, cort_home, _bin) = installed_root();
    let install_root = home.join("cortexyoung");
    // Binary first, sources second: the target dir holds the previous build. The sleep is
    // load-bearing — filesystem timestamps are coarser than two back-to-back writes, and the
    // comparison this test exists to drive is strict (`src > bin`), so the two sides must not
    // land in one timestamp tick.
    let new_bin = tempfile::tempdir().unwrap();
    fs::write(new_bin.path().join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let tree = tempfile::tempdir().unwrap();
    let src = tree.path().join("rust/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(tree.path().join("rust/Cargo.toml"), "[package]\n").unwrap();
    fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(cort_home.join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    let comps = cort::upgrade::diagnose(&DiagnoseInputs {
        install_root: &install_root,
        new_tree: tree.path(),
        home: &home,
        keep_mine: false,
        new_binary: new_bin.path().join("cort").as_path(),
    });
    let b = comps.iter().find(|c| c.name == "binary").unwrap();
    assert!(
        matches!(b.state, ComponentState::Drifted),
        "identical bytes cannot mean current when the build predates the sources: {b:?}"
    );
    assert!(
        b.detail.contains("stale"),
        "the drift must name a stale build, not masquerade as content drift: {b:?}"
    );
}

/// The direction guard: a binary built AFTER the sources is not stale, and matching bytes
/// still read Current — the check must fire on ordering, not on the mere existence of a
/// `rust/src` beside the fixture.
#[test]
fn a_new_binary_newer_than_its_sources_still_reads_current_when_bytes_match() {
    use cort::upgrade::{ComponentState, DiagnoseInputs};
    let ((_r, _h, _b), _root, home, cort_home, _bin) = installed_root();
    let install_root = home.join("cortexyoung");
    // Sources first, binary second: this is a build of the tree as it stands.
    let tree = tempfile::tempdir().unwrap();
    let src = tree.path().join("rust/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(tree.path().join("rust/Cargo.toml"), "[package]\n").unwrap();
    fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
    let new_bin = tempfile::tempdir().unwrap();
    fs::write(new_bin.path().join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    fs::write(cort_home.join("cort"), "#!/bin/sh\nsame payload\n").unwrap();
    let comps = cort::upgrade::diagnose(&DiagnoseInputs {
        install_root: &install_root,
        new_tree: tree.path(),
        home: &home,
        keep_mine: false,
        new_binary: new_bin.path().join("cort").as_path(),
    });
    let b = comps.iter().find(|c| c.name == "binary").unwrap();
    assert!(
        matches!(b.state, ComponentState::Current),
        "a fresh build with matching bytes is genuinely current: {b:?}"
    );
}

// ── generation prune ────────────────────────────────────────────────────
// Generations are `cort-<12 hex>` directories beside the `cort` symlink. Every upgrade
// creates one and nothing removed the superseded ones. The prune removes what an
// activation superseded and keeps exactly two: the live generation and the one it
// replaced, which is the rollback path. "The one it replaced" is a fact the caller read
// off the symlink BEFORE activating, so it is passed in -- inferring it from directory
// mtimes was wrong whenever a generation was re-activated rather than re-created.

fn gen_dir(install_root: &std::path::Path, name: &str) {
    fs::create_dir_all(install_root.join(name).join("pack")).unwrap();
}

fn live_link(install_root: &std::path::Path, name: &str) {
    std::os::unix::fs::symlink(install_root.join(name), install_root.join("cort")).unwrap();
}

#[test]
fn prune_keeps_the_live_generation_and_the_one_it_replaced_and_removes_the_rest() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    for g in [
        "cort-aaaaaaaaaaaa", // live
        "cort-bbbbbbbbbbbb", // replaced by the activation
        "cort-cccccccccccc",
        "cort-dddddddddddd",
    ] {
        gen_dir(r, g);
    }
    live_link(r, "cort-aaaaaaaaaaaa");
    // Neighbours a generation-named glob must never eat: the manifest, the deploy log,
    // a crashed installer's staging dir, and a `cort-` name that is not a 12-hex id.
    fs::write(r.join("manifest"), "cort_bin:x\n").unwrap();
    fs::write(r.join("deploy.log"), "").unwrap();
    fs::create_dir(r.join(".cort-staging.4242")).unwrap();
    fs::create_dir(r.join("cort-shorthand")).unwrap();

    let report = cort::upgrade::prune_generations(r, Some("cort-bbbbbbbbbbbb")).unwrap();

    assert_eq!(report.skipped, None);
    assert_eq!(report.live.as_deref(), Some("cort-aaaaaaaaaaaa"));
    assert_eq!(report.kept_previous.as_deref(), Some("cort-bbbbbbbbbbbb"));
    let mut removed = report.removed.clone();
    removed.sort();
    assert_eq!(removed, vec!["cort-cccccccccccc", "cort-dddddddddddd"]);
    assert!(report.failed.is_empty());
    for kept in [
        "cort",
        "cort-aaaaaaaaaaaa",
        "cort-bbbbbbbbbbbb",
        "manifest",
        "deploy.log",
        ".cort-staging.4242",
        "cort-shorthand",
    ] {
        assert!(
            r.join(kept).symlink_metadata().is_ok(),
            "{kept} should survive the prune"
        );
    }
    for gone in ["cort-cccccccccccc", "cort-dddddddddddd"] {
        assert!(
            r.join(gone).symlink_metadata().is_err(),
            "{gone} should be removed"
        );
    }
}

/// The replaced generation is the one the caller names, not the newest directory. Here the
/// replaced one is the OLDEST on disk -- the shape a re-activated generation leaves.
#[test]
fn the_replaced_generation_is_the_one_named_not_the_newest_directory() {
    use std::time::{Duration, SystemTime};
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    for g in [
        "cort-aaaaaaaaaaaa",
        "cort-bbbbbbbbbbbb",
        "cort-cccccccccccc",
    ] {
        gen_dir(r, g);
    }
    live_link(r, "cort-aaaaaaaaaaaa");
    // mtime set last: creating the pack subdir stamps the parent with `now`.
    fs::File::open(r.join("cort-bbbbbbbbbbbb"))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(900))
        .unwrap();

    let report = cort::upgrade::prune_generations(r, Some("cort-bbbbbbbbbbbb")).unwrap();

    assert_eq!(report.removed, vec!["cort-cccccccccccc"]);
    assert!(
        r.join("cort-bbbbbbbbbbbb").is_dir(),
        "the named one survives"
    );
}

#[test]
fn nothing_superseded_removes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    for g in ["cort-aaaaaaaaaaaa", "cort-bbbbbbbbbbbb"] {
        gen_dir(r, g);
    }
    live_link(r, "cort-aaaaaaaaaaaa");

    // An identical rebuild re-activates the same generation: previous == live.
    let same = cort::upgrade::prune_generations(r, Some("cort-aaaaaaaaaaaa")).unwrap();
    assert!(same.removed.is_empty());
    assert!(same.skipped.is_some());
    // No previous known (first install, or the link was unreadable before activation).
    let unknown = cort::upgrade::prune_generations(r, None).unwrap();
    assert!(unknown.removed.is_empty());
    assert!(unknown.skipped.is_some());
    // A "previous" that is not a generation on disk anchors nothing.
    let ghost = cort::upgrade::prune_generations(r, Some("cort-eeeeeeeeeeee")).unwrap();
    assert!(ghost.removed.is_empty());
    assert!(r.join("cort-bbbbbbbbbbbb").is_dir());
}

#[test]
fn a_live_link_that_is_not_an_existing_generation_removes_nothing() {
    for case in ["dangling", "file", "wrong-shape", "outside"] {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let r = root.path();
        for g in [
            "cort-aaaaaaaaaaaa",
            "cort-bbbbbbbbbbbb",
            "cort-cccccccccccc",
        ] {
            gen_dir(r, g);
        }
        match case {
            // Names a well-formed id that is not on disk.
            "dangling" => live_link(r, "cort-ffffffffffff"),
            // Points at a file inside a generation, e.g. `.../cort-x/cort`.
            "file" => {
                fs::write(r.join("cort-aaaaaaaaaaaa/cort"), "").unwrap();
                std::os::unix::fs::symlink(r.join("cort-aaaaaaaaaaaa/cort"), r.join("cort"))
                    .unwrap();
            }
            // A directory that exists but is not named like a generation.
            "wrong-shape" => {
                fs::create_dir(r.join("cort-shorthand")).unwrap();
                live_link(r, "cort-shorthand");
            }
            // A well-formed name in a DIFFERENT directory: the same name, not our generation.
            _ => {
                gen_dir(elsewhere.path(), "cort-aaaaaaaaaaaa");
                std::os::unix::fs::symlink(
                    elsewhere.path().join("cort-aaaaaaaaaaaa"),
                    r.join("cort"),
                )
                .unwrap();
            }
        }

        let report = cort::upgrade::prune_generations(r, Some("cort-bbbbbbbbbbbb")).unwrap();

        assert_eq!(report.live, None, "{case}");
        assert!(report.removed.is_empty(), "{case}: {report:?}");
        assert!(report.skipped.is_some(), "{case}");
        for g in [
            "cort-aaaaaaaaaaaa",
            "cort-bbbbbbbbbbbb",
            "cort-cccccccccccc",
        ] {
            assert!(r.join(g).is_dir(), "{case}: {g} must survive");
        }
    }
}

#[test]
fn live_generation_reads_only_a_link_that_resolves_to_a_generation_here() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    assert_eq!(cort::upgrade::live_generation(r), None, "no link at all");
    gen_dir(r, "cort-aaaaaaaaaaaa");
    live_link(r, "cort-aaaaaaaaaaaa");
    assert_eq!(
        cort::upgrade::live_generation(r).as_deref(),
        Some("cort-aaaaaaaaaaaa")
    );
}

/// A full `install.sh` holds the installer lock for its whole stage-and-activate. A prune
/// that ran under it could delete the generation that install is about to flip to.
#[test]
fn a_held_installer_lock_defers_the_prune() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    for g in [
        "cort-aaaaaaaaaaaa",
        "cort-bbbbbbbbbbbb",
        "cort-cccccccccccc",
    ] {
        gen_dir(r, g);
    }
    live_link(r, "cort-aaaaaaaaaaaa");
    let _held = cort::upgrade::try_exclusive_lock(&r.join(".install.lock")).unwrap();

    let report = cort::upgrade::prune_generations(r, Some("cort-bbbbbbbbbbbb")).unwrap();

    assert!(report.removed.is_empty());
    assert!(report.skipped.is_some());
    assert!(r.join("cort-cccccccccccc").is_dir());
}

/// A removal that fails says why, and what it could not remove is not reported as removed.
#[test]
fn a_failed_removal_names_the_cause() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    for g in [
        "cort-aaaaaaaaaaaa",
        "cort-bbbbbbbbbbbb",
        "cort-cccccccccccc",
    ] {
        gen_dir(r, g);
    }
    live_link(r, "cort-aaaaaaaaaaaa");
    fs::write(r.join("cort-cccccccccccc/pack/rule.yml"), "x").unwrap();
    let pack = r.join("cort-cccccccccccc/pack");
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o555)).unwrap();
    // root ignores directory permissions; the scenario is not constructible there.
    if fs::write(pack.join("probe"), "").is_ok() {
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let report = cort::upgrade::prune_generations(r, Some("cort-bbbbbbbbbbbb")).unwrap();
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "cort-cccccccccccc");
    assert!(!report.failed[0].1.is_empty(), "the cause is carried");
}

/// `--ack` names are validated against this run's diagnosis: a typo must not be persisted
/// forever as a name that will never match anything.
#[test]
fn unknown_acks_reports_only_names_the_diagnosis_does_not_have() {
    use cort::upgrade::{unknown_acks, ComponentState};
    let comps = vec![
        comp("shim", ComponentState::Drifted),
        comp("skill_cort", ComponentState::Current),
    ];
    let req = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(unknown_acks(&req(&["shim", "skill_cort"]), &comps).is_empty());
    assert_eq!(
        unknown_acks(&req(&["skill_ast_grp"]), &comps),
        vec!["skill_ast_grp".to_string()]
    );
    // all-or-nothing input: valid and invalid mixed reports just the invalid ones, in order
    assert_eq!(
        unknown_acks(&req(&["bogus", "shim", "nope"]), &comps),
        vec!["bogus".to_string(), "nope".to_string()]
    );
}
