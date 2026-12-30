//! Evaluation harness for `cort`, as a sibling crate to the product crate.
//!
//! Dev-only. `install.sh` never builds or ships anything in here, and the product crate must not
//! depend on it. It measures the product from transcripts, usage rows and snapshots, and holds the
//! repository gate and the CI triage.

pub mod capture_gap;
pub mod ci_triage;
pub mod cost_audit;
pub mod cost_trial;
pub mod demand;
pub mod hook_timeouts;
pub mod recall_hits;
pub mod recall_sql;
pub mod strength_replay;
pub mod time;
pub mod tokens;
pub mod uptake;
pub mod uptake_judge;
pub mod which;
