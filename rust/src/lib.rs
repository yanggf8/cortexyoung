pub mod afk;
pub mod afk_local;
pub mod afk_snapshot;
pub mod afk_store;
pub mod ast_grep;
pub mod board_identity;
pub mod chunker;
pub mod collect;
pub mod coverage;
pub mod cron;
pub mod data_dir;
pub mod db;
pub mod errors;
pub mod gate;
pub mod graph;
pub mod handoff;
pub mod handoff_store;
pub mod heal;
pub mod health;
pub mod hook;
pub mod hook_recall;
pub mod hook_trace;
pub mod impact;
pub mod incremental;
pub mod indexer;
pub mod install;
pub mod lifecycle_store;
pub mod measure;
pub mod measure_progress;
pub mod measure_store;
pub mod memory;
pub mod memory_lifecycle;
pub mod memory_search;
pub mod memory_store;
pub mod memory_strength;
pub mod memory_tiers;
mod network_timeout;
pub mod notes;
pub mod notes_kick;
pub mod notes_upload;
pub mod pack;
pub mod probe;
pub mod project_candidates;
pub mod question;
pub mod question_store;
pub mod remind;
pub mod remind_snapshot;
pub mod remind_store;
pub mod remote;
pub mod render;
pub mod role;
pub mod role_store;
pub mod scan;
pub mod seed_store;
pub mod settings;
pub mod settings_kimi;
pub mod settings_sidecar;
pub mod settings_toml;
pub mod snap_seed;
pub mod staleness;
pub mod telemetry;
pub mod transcript;
pub mod upgrade;
pub mod usage;
pub mod wake;
pub mod wake_check;
pub mod wake_check_store;
pub mod zonein;
pub mod zoneout;

/// The commit this binary was built from: 40 hex digits, optionally `-dirty`, or `unknown`
/// (see `build.rs`). `cort --version` prints its short form and `cort measure` uploads it whole.
pub const BUILD_COMMIT: &str = env!("CORT_GIT_COMMIT");

/// `BUILD_COMMIT` cut to 8 hex digits, keeping a `-dirty` suffix; `unknown` stays `unknown`.
pub fn short_commit(commit: &str) -> String {
    match commit.strip_suffix("-dirty") {
        Some(head) => format!("{}-dirty", head.chars().take(8).collect::<String>()),
        None if commit.len() == 40 => commit.chars().take(8).collect(),
        None => commit.to_string(),
    }
}

#[cfg(test)]
mod build_tests {
    #[test]
    fn short_commit_handles_multibyte_boundaries() {
        assert_eq!(super::short_commit("abcdefg界-dirty"), "abcdefg界-dirty");
        assert_eq!(
            super::short_commit(&format!("abcdefg界{}", "a".repeat(30))),
            "abcdefg界"
        );
    }
}
