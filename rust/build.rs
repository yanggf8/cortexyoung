//! Embeds the commit this binary was built from as `CORT_GIT_COMMIT`.
//!
//! Which build a machine runs used to live only in hand-written ledger claims, and on 2026-12-07
//! one of them was found ten days stale (i51149R3050 had been upgraded on 11-27; the ledger still
//! said it had not). `cort measure` uploads this value, so the report can show it as a reading
//! instead of a claim.
//!
//! The value is the full 40-hex HEAD, with `-dirty` appended when a tracked file the binary is
//! built from (`src/`, the manifest, the lock file, this script) differs from HEAD, or `unknown`
//! when git or the repository is unavailable (a tarball build). It is never guessed: a missing
//! reading must read as missing.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let crate_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let commit = match git(&crate_dir, &["rev-parse", "HEAD"]) {
        Some(head) if head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit()) => {
            // Only what the binary is built from: an edit to tests/, evals/ or docs/ is not in it.
            match git(
                &crate_dir,
                &[
                    "status",
                    "--porcelain",
                    "--untracked-files=no",
                    "--",
                    "src",
                    "Cargo.toml",
                    "Cargo.lock",
                    "build.rs",
                ],
            ) {
                Some(status) if status.is_empty() => head,
                Some(_) => format!("{head}-dirty"),
                None => "unknown".to_string(),
            }
        }
        _ => "unknown".to_string(),
    };
    println!("cargo:rustc-env=CORT_GIT_COMMIT={commit}");

    // Rerun when HEAD moves (a commit, checkout, pull) or the crate's files change (dirtiness).
    // Naming any path turns off cargo's default of rerunning on every package file, so the
    // crate's own inputs are named too.
    for path in ["src", "Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={path}");
    }
    if let Some(git_dir) = git(&crate_dir, &["rev-parse", "--absolute-git-dir"]) {
        let git_dir = PathBuf::from(git_dir);
        for name in ["HEAD", "index", "packed-refs"] {
            println!("cargo:rerun-if-changed={}", git_dir.join(name).display());
        }
        if let Some(reference) = git(&crate_dir, &["symbolic-ref", "-q", "HEAD"]) {
            println!(
                "cargo:rerun-if-changed={}",
                git_dir.join(reference).display()
            );
        }
    }
}
