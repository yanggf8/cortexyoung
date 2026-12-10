//! Fleet-wide presence snapshot: a local trigger only, never authoritative state.
use crate::afk::Status;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub const STALE_AFTER_NS: i128 = 600_000_000_000;

/// Times are epoch nanoseconds. `away_id` is the AFK-period deduplication key for a3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub afk: bool,
    pub since: Option<i128>,
    pub until: Option<i128>,
    pub away_id: Option<String>,
    pub maybe_back_at: Option<i128>,
    pub read_at_ns: i128,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Known(Snapshot),
    Unknown,
    Stale,
}

/// The wall clock in epoch nanoseconds, the unit every stamp here uses.
pub fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

pub fn read(dir: &Path, now_ns: i128) -> Read {
    let snapshot = fs::read(dir.join("afk-snapshot.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Snapshot>(&bytes).ok());
    let Some(snapshot) = snapshot else {
        return Read::Unknown;
    };
    if snapshot.afk
        && (snapshot.since.is_none() || snapshot.away_id.as_deref().is_none_or(str::is_empty))
    {
        return Read::Unknown;
    }
    if now_ns.saturating_sub(snapshot.read_at_ns) > STALE_AFTER_NS || snapshot.read_at_ns > now_ns {
        return Read::Stale;
    }
    Read::Known(snapshot)
}

/// `as_of_ns` is when `status` was true: a reader passes its clock from before the read, a writer
/// (`afk on`/`off`) its clock from after the write. Failures never call this.
pub fn write(dir: &Path, status: &Status, as_of_ns: i128) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    // A slower earlier read must not replace a newer snapshot. Judged by the clock now, so a
    // snapshot stamped in the future (the clock stepped back) is stale and never blocks a write.
    if matches!(read(dir, now_ns()), Read::Known(s) if s.read_at_ns > as_of_ns) {
        return Ok(());
    }
    let snapshot = Snapshot {
        afk: status.afk,
        since: status.since,
        until: status.until,
        away_id: status.away_id.clone(),
        maybe_back_at: status.maybe_back_at,
        read_at_ns: as_of_ns,
    };
    let stamp = now_ns();
    let tmp = dir.join(format!(".afk.{}.{stamp}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(&snapshot)?)?;
        fs::rename(&tmp, dir.join("afk-snapshot.json"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn persist(status: &Status, as_of_ns: i128) {
    let _ = write(&crate::data_dir::data_dir(), status, as_of_ns);
}
