//! The cache directory and the two hash helpers its file names and rows are keyed by.

use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub fn project_id_for(real_path: &str) -> String {
    hex_lower(&Sha256::digest(real_path.as_bytes()))
}

/// Lowercase hex, zero-padded per byte — byte-for-byte what generic-array's `LowerHex` produced
/// before sha2 0.11 moved digest output to hybrid-array and dropped the impl. The output must
/// stay identical: these strings are stored (project ids, skill stamps) and compared against rows and files written by older binaries.
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .expect("HOME is required to resolve the default cache dir (JS os.homedir())")
}

pub fn cache_dir() -> PathBuf {
    // JS: process.env.CORT_CACHE_DIR ?? path.join(os.homedir(), '.cache', 'cortex-ng')
    // Empty string is not nullish in JS, so a set-but-empty env var wins.
    match std::env::var("CORT_CACHE_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => home_dir().join(".cache").join("cortex-ng"),
    }
}
