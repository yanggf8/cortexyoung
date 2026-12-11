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
    /// The newest state event's `at_ns` (`None`: the table held no `away`/`back`).
    #[serde(default)]
    pub state_at_ns: Option<i128>,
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

pub fn load(dir: &Path) -> Option<Snapshot> {
    fs::read(dir.join("afk-snapshot.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Snapshot>(&bytes).ok())
}

pub fn read(dir: &Path, now_ns: i128) -> Read {
    let Some(snapshot) = load(dir) else {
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

/// The lock file beside the snapshot: compare-then-rename is one critical section under it, so
/// an older writer held before its load cannot land after a newer writer's rename.
const LOCK_NAME: &str = ".afk-snapshot.lock";
/// How long [`write`] retries the lock without blocking before giving up unwritten: the next
/// writer repairs the snapshot, and a hook must never wait on another writer unboundedly.
const LOCK_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

/// Take the snapshot lock (an exclusive `flock` on [`LOCK_NAME`], reused from the upgrade
/// locks), retrying without blocking for at most [`LOCK_BUDGET`] in total. `None`: contention
/// outlasted the budget, or the lock file cannot be opened — the caller gives up unwritten.
/// The lock file is created `0600` beside the snapshot, inside the `0700` data directory.
fn try_snapshot_lock(dir: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = dir.join(LOCK_NAME);
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).mode(0o600);
    match options.open(&path) {
        Ok(_) => {}
        Err(_) => return None,
    }
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    let deadline = std::time::Instant::now() + LOCK_BUDGET;
    loop {
        match crate::upgrade::try_exclusive_lock(&path) {
            Ok(file) => return Some(file),
            Err(crate::upgrade::LockError::AdmissionBusy) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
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
    // The whole compare-then-rename below is one critical section under the lock, held to the
    // rename. Nothing slow runs inside it (one small load, one small write). A writer that
    // cannot take the lock within the budget writes nothing and answers success, like the
    // stale-file guard below: the next writer repairs the cache.
    let Some(_guard) = try_snapshot_lock(dir) else {
        return Ok(());
    };
    // Ordered by the state first: the newest state event's `at_ns`, then (same event only) the
    // clock stamp, which refreshes staleness and `maybe_back_at`. A clock stamp alone would let
    // an `afk on` whose answer came back late overwrite an `off` recorded meanwhile.
    // - The table is append-only, so the newest `at_ns` a reader can see never goes down. Past
    //   `afk_store`'s 10-minute skew cap a writer stamps its own earlier clock: its event is not
    //   the newest, every read still folds the far-ahead one, and both snapshots carry that same
    //   event, so the later stamp wins.
    // - An empty table (`None`) is older than any event, so it never replaces one. A database
    //   that was replaced or emptied is why the rule only guards a file that is still current:
    //   once it ages out nothing refreshes it, and any write lands.
    // - Judged by the clock now, so a file stamped in the future (the clock stepped back) never
    //   blocks a write.
    let now = now_ns();
    if load(dir).is_some_and(|old| {
        old.read_at_ns <= now
            && now.saturating_sub(old.read_at_ns) <= STALE_AFTER_NS
            && (old.state_at_ns, old.read_at_ns) > (status.state_at, as_of_ns)
    }) {
        return Ok(());
    }
    let snapshot = Snapshot {
        afk: status.afk,
        since: status.since,
        until: status.until,
        away_id: status.away_id.clone(),
        maybe_back_at: status.maybe_back_at,
        state_at_ns: status.state_at,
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
