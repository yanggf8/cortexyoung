//! The cache directory and the project id every usage row carries.

use cort::db::{cache_dir, project_id_for};
use std::path::PathBuf;

/// B-10
#[test]
fn project_id_is_a_stable_sha256_of_the_real_path() {
    let a = project_id_for("/tmp/some/project");
    assert!(
        a.len() == 64
            && a.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "expected 64 lowercase hex, got {a}"
    );
    assert_eq!(a, project_id_for("/tmp/some/project"));
    assert_ne!(a, project_id_for("/tmp/other/project"));
}

/// One test, because both halves mutate the process environment.
#[test]
fn the_cache_dir_is_the_override_or_cortex_ng_under_home() {
    let previous = std::env::var_os("CORT_CACHE_DIR");
    // SAFETY: the only test in this binary that touches the environment.
    unsafe { std::env::set_var("CORT_CACHE_DIR", "/tmp/elsewhere") };
    assert_eq!(cache_dir(), PathBuf::from("/tmp/elsewhere"));
    // SAFETY: as above.
    unsafe { std::env::remove_var("CORT_CACHE_DIR") };
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    assert_eq!(cache_dir(), home.join(".cache/cortex-ng"));
    if let Some(value) = previous {
        // SAFETY: as above.
        unsafe { std::env::set_var("CORT_CACHE_DIR", value) };
    }
}
