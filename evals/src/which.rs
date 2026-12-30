//! Resolve a bare binary name against PATH without spawning anything.

use std::path::Path;

pub fn resolve_binary(bin: &str) -> Option<String> {
    if bin.contains('/') {
        return if Path::new(bin).exists() {
            Some(bin.to_string())
        } else {
            None
        };
    }
    for dir in std::env::split_paths(std::env::var("PATH").as_deref().unwrap_or("")) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}
