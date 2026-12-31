//! Local seed file storage and transcript-window reading for the wake hooks
//! (`2026-12-10-wake-compact-defaults-design.md` §3.1, §3.3, §3.5, §13.7-13.8).
//!
//! The seed file is `seeds/<sha256(session) hex>.json` under the memory data directory
//! ([`crate::data_dir::data_dir`], the same directory `wake-renew` hashes session ids into):
//! the session id is hashed, as there and in the reminder snapshot, so it never becomes a path
//! component. The directory is 0700 and the file 0600; a symlink or a non-regular file at the
//! target is refused before writing, as `memory_store`'s token file refuses one. Writes go to a
//! temp file, then a rename. It may hold a background task's `output_path`, which never leaves
//! the machine; the db form ([`crate::snap_seed::Seed::to_db`]) is what is written to the
//! shared database instead.

use crate::snap_seed::{Seed, MAX_SEED_BYTES};
use std::fs;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// The transcript window: the last 16 MiB (§3.3).
pub const WINDOW_BYTES: u64 = 16 * 1024 * 1024;
/// Seed files older than this are removed by a write that can take the seed-sweep lock (§3.1,
/// #48), except one a live ended marker still needs (#46).
pub const SEED_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A `.tmp` leftover is removed by a write only once it is older than this: a younger temp
/// file may belong to a live writer on this machine that has not renamed it yet, while a
/// watchdog leftover is older by the time any later write runs.
pub const TMP_MAX_AGE: Duration = Duration::from_secs(60);

/// The seed-sweep lock, directly under the memory data directory (not inside `seeds/`, whose
/// files it guards): an ending session holds it shared from before it reads its seed file
/// until its last use of that file, and a sweep takes it exclusive (#48), so a sweep can never
/// fall between that read and the marker write that names the file.
const SWEEP_LOCK_NAME: &str = ".seed-sweep.lock";
/// How long [`try_sweep_shared_lock`] retries without blocking before the end runs unguarded:
/// the sweep it guards against is best-effort, and a hook must never wait on another end
/// unboundedly.
const SWEEP_LOCK_BUDGET: Duration = Duration::from_millis(200);

/// The seed-sweep lock file under the memory data directory `base`, 0600.
pub fn sweep_lock_path(base: &Path) -> PathBuf {
    base.join(SWEEP_LOCK_NAME)
}

/// Open the seed-sweep lock file for BOTH sides: create, write, never truncate, 0600 at
/// creation, and on unix refusing to follow a symlink or to wait on a FIFO
/// (`O_NOFOLLOW` / `O_NONBLOCK`) before refusing anything that is not a regular file. A
/// symlink or a FIFO in its place reads as "no lock": the end runs unguarded, a write skips
/// its sweep, and nothing blocks. (No `set_permissions`: through a symlink it would change
/// the target's mode.)
fn open_sweep_lock(base: &Path) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(sweep_lock_path(base)).ok()?;
    file.metadata().ok()?.file_type().is_file().then_some(file)
}

/// Take the shared side of the seed-sweep lock, retrying without blocking for at most
/// [`SWEEP_LOCK_BUDGET`] in 10 ms steps (as the AFK snapshot's lock retries). `None` --
/// contention outlasted the budget, or the lock file cannot be opened or is not a regular
/// file -- means the caller goes on exactly as today: this never blocks and never fails a
/// hook.
pub fn try_sweep_shared_lock(base: &Path) -> Option<fs::File> {
    let file = open_sweep_lock(base)?;
    let deadline = Instant::now() + SWEEP_LOCK_BUDGET;
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Some(file),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Take the exclusive side in one non-blocking try: `None` -- contention, or the lock file
/// cannot be opened or is not a regular file -- skips this write's sweep; a later write
/// sweeps.
fn try_sweep_exclusive(base: &Path) -> Option<fs::File> {
    let file = open_sweep_lock(base)?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

/// Whether `base`'s `seeds/` directory itself is a symlink: reading or removing through a
/// symlinked directory would act on another directory's files, so both refuse it (writing
/// already does).
fn seeds_dir_is_symlink(base: &Path) -> bool {
    fs::symlink_metadata(seed_dir(base)).is_ok_and(|m| m.file_type().is_symlink())
}

/// The seeds directory under the memory data directory `base`.
pub fn seed_dir(base: &Path) -> PathBuf {
    base.join("seeds")
}

/// The seed file for `session`: the full sha256 hex of the session id, as `wake-renew` and the
/// reminder snapshot already hash it (there truncated to 16 chars, here the whole hex, §3.1).
pub fn seed_path(base: &Path, session: &str) -> PathBuf {
    seed_dir(base).join(format!("{}.json", crate::memory::hash(session.as_bytes())))
}

fn refuse_non_regular(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{} must not be a symlink", path.display()))
        }
        Ok(meta) if !meta.file_type().is_file() => {
            Err(format!("{} must be a regular file", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Read the session's local seed and the exact bytes it came from (the bytes are what
/// `hook-sleep` compares before removing the file, §3.1). `None` when the file is missing, a
/// symlink, not a regular file, or does not parse: all read as "no local file".
pub fn read_seed(base: &Path, session: &str) -> Option<(Seed, Vec<u8>)> {
    if seeds_dir_is_symlink(base) {
        return None;
    }
    let path = seed_path(base, session);
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let seed: Seed = serde_json::from_slice(&bytes).ok()?;
    Some((seed, bytes))
}

/// Remove `.tmp` leftovers older than [`TMP_MAX_AGE`] and `.json` files older than
/// [`SEED_MAX_AGE`] in `dir`: the seeds directory, and the zoneout nudge's marker directory.
/// A `.tmp` left by a watchdog exit is removed by a later write once it is that old (§13.7);
/// a younger one may be a live writer's temp and survives. Errors are ignored, as the
/// reminder snapshot's pruning ignores them.
pub(crate) fn sweep(dir: &Path) {
    sweep_except(dir, |_| false);
}

/// [`sweep`], leaving an old `.json` file whose name `needed` says something still waits for.
fn sweep_except(dir: &Path, needed: impl Fn(&str) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_tmp = name.starts_with(".tmp.") || name.ends_with(".tmp") || name.contains(".tmp.");
        let is_seed = name.ends_with(".json");
        if !is_tmp && !is_seed {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        let old_tmp = is_tmp && age.is_some_and(|age| age > TMP_MAX_AGE);
        let old = is_seed && age.is_some_and(|age| age > SEED_MAX_AGE);
        if (old_tmp || (old && !needed(name))) && entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Write `seed` to the session's local file, capping it at [`MAX_SEED_BYTES`] first (the
/// oldest items drop first). Returns how many items the cap dropped. Refuses a symlink or a
/// non-regular file at the target, writes a temp file (0600) and renames it over the target,
/// and runs the [`sweep`] -- only while it holds the sweep lock's exclusive side, so a write
/// beside a running end skips it and a later write sweeps (#48) -- which leaves a seed file
/// its session's live ended marker still needs for the re-send (#46).
pub fn write_seed(base: &Path, session: &str, seed: &mut Seed) -> Result<usize, String> {
    let dropped = seed.cap_bytes(MAX_SEED_BYTES);
    write_seed_capped(base, session, seed)?;
    Ok(dropped)
}

/// Write an already-capped seed (the caller took the drop count from `cap_bytes` itself).
pub fn write_seed_capped(base: &Path, session: &str, seed: &Seed) -> Result<(), String> {
    let dir = seed_dir(base);
    private_dir(&dir)?;
    sweep_seeds(base, None);

    let body = serde_json::to_vec(seed).map_err(|e| e.to_string())?;
    replace_file(&dir, &seed_path(base, session), &body)
}

/// Sweep the seeds directory, sparing what a live ended marker still needs (#46) and the file of
/// the session `keep`. Only under the exclusive side of the sweep lock, in one non-blocking try
/// (#48): beside a running end it does nothing, and a later write sweeps.
pub fn sweep_seeds(base: &Path, keep: Option<&str>) {
    if seeds_dir_is_symlink(base) {
        return;
    }
    let keep = keep.map(|session| seed_path(base, session));
    let dir = seed_dir(base);
    if let Some(_sweep) = try_sweep_exclusive(base) {
        sweep_except(&dir, |name| {
            keep.as_ref().is_some_and(|path| *path == dir.join(name))
                || marker_needs_seed(base, name)
        });
    }
}

/// Whether the seed file called `name` still has a marker that can be re-sent: a session's marker
/// has its seed file's name (a note-only one has another, and needs no seed file). A marker that
/// is there but cannot be read now may read later, so it counts until it is pruned itself.
fn marker_needs_seed(base: &Path, name: &str) -> bool {
    let path = ended_dir(base).join(name);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).is_ok_and(|marker| {
            marker_is_fresh(&marker, crate::remind_store::now_ns().unwrap_or(0))
        }),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Create `dir` as a 0700 directory, refusing a symlink in its place.
pub(crate) fn private_dir(dir: &Path) -> Result<(), String> {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{} must not be a symlink", dir.display()));
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Replace `path` (inside `dir`) with `body` through a 0600 temp file and a rename, refusing a
/// symlink or a non-regular file at the target.
pub(crate) fn replace_file(dir: &Path, path: &Path, body: &[u8]) -> Result<(), String> {
    replace_file_with(dir, path, body, true)
}

/// [`replace_file`] without the fsync, for a prompt hook's throwaway state. On a busy disk one
/// fsync outlasts the hook's 5 s limit, and a file lost to a power cut only restarts a count.
pub(crate) fn replace_file_unsynced(dir: &Path, path: &Path, body: &[u8]) -> Result<(), String> {
    replace_file_with(dir, path, body, false)
}

fn replace_file_with(dir: &Path, path: &Path, body: &[u8], sync: bool) -> Result<(), String> {
    refuse_non_regular(path)?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".tmp.{}.{}.tmp", std::process::id(), stamp));
    let write = (|| -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(body)?;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write.map_err(|e| e.to_string())
}

/// Remove the session's local file only when its bytes are still `expected` -- the bytes
/// `hook-sleep` read -- so a later write is never lost (§3.1). Returns whether it removed.
pub fn remove_if_unchanged(base: &Path, session: &str, expected: &[u8]) -> bool {
    if seeds_dir_is_symlink(base) {
        return false;
    }
    let path = seed_path(base, session);
    if fs::symlink_metadata(&path)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.file_type().is_file())
    {
        return false;
    }
    fs::read(&path).is_ok_and(|bytes| bytes == expected) && fs::remove_file(&path).is_ok()
}

// #41 A: the ended markers, `ended/<sha256(session)>.json` under the memory data
// directory. A non-headless `hook-sleep` writes one before any network call -- session,
// project, role, seat, pane, ended-at, harness, and the event id and `recorded_at` the
// sleep will use -- so a failed read, a failed or unknown write, a timeout or a watchdog
// exit can never lose the session's end-of-session handover: the next non-headless
// `hook-wake` on that machine for the same project rebuilds the sleep from the marker plus
// the seed file and re-sends it as `INSERT OR IGNORE` with the same id. Same 0700/0600,
// no-symlink, temp+rename helpers as the seed file; pruned after 7 days like seeds.

/// The ended-marker directory under the memory data directory `base`.
pub fn ended_dir(base: &Path) -> PathBuf {
    base.join("ended")
}

/// The ended-marker path for `session`: the full sha256 hex of the session id, as the
/// seed file hashes it.
pub fn ended_path(base: &Path, session: &str) -> PathBuf {
    ended_dir(base).join(format!("{}.json", crate::memory::hash(session.as_bytes())))
}

/// Where `marker` lies: its session's own path, or, for a note-only one, a path per project.
fn marker_path(base: &Path, marker: &crate::handoff::EndedMarker) -> PathBuf {
    if !marker.note_only {
        return ended_path(base, &marker.session);
    }
    let name = format!("{}\0{}", marker.session, marker.project);
    ended_dir(base).join(format!("{}.json", crate::memory::hash(name.as_bytes())))
}

/// Write the ended marker for its own session (0700 directory, 0600 temp+rename, refusing
/// a symlinked directory or a symlink at the target, pruning as every seed write does).
pub fn write_ended_marker(base: &Path, marker: &crate::handoff::EndedMarker) -> Result<(), String> {
    let dir = ended_dir(base);
    private_dir(&dir)?;
    sweep(&dir);
    let body = serde_json::to_vec(marker).map_err(|e| e.to_string())?;
    replace_file(&dir, &marker_path(base, marker), &body)
}

/// Read the session's ended marker: `None` when missing, a symlink, not a regular file, or
/// undecodable -- all read as "no marker".
pub fn read_ended_marker(base: &Path, session: &str) -> Option<crate::handoff::EndedMarker> {
    read_marker_at(base, &ended_path(base, session))
}

fn read_marker_at(base: &Path, path: &Path) -> Option<crate::handoff::EndedMarker> {
    if fs::symlink_metadata(ended_dir(base)).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Whether `marker` is young enough to be re-sent.
fn marker_is_fresh(marker: &crate::handoff::EndedMarker, now: i128) -> bool {
    now - i128::from(marker.ended_at_ns) <= SEED_MAX_AGE.as_nanos() as i128
}

/// Whether `marker` is still the one on disk.
pub fn marker_stands(base: &Path, marker: &crate::handoff::EndedMarker) -> bool {
    read_marker_at(base, &marker_path(base, marker))
        .is_some_and(|now| now.event_id == marker.event_id)
}

/// Remove `marker` while it is still the one on disk.
pub fn remove_marker(base: &Path, marker: &crate::handoff::EndedMarker) -> bool {
    marker_stands(base, marker) && fs::remove_file(marker_path(base, marker)).is_ok()
}

/// The largest marker read: far above a full handover, so only a damaged file is refused.
const MAX_MARKER_BYTES: u64 = 256 * 1024;

/// Every usable ended marker under `base`, oldest ended first. Only a file named for the
/// session it holds counts, so a temporary file, a copy or a damaged one is never re-sent.
pub fn ended_markers(base: &Path) -> Vec<crate::handoff::EndedMarker> {
    if fs::symlink_metadata(ended_dir(base)).is_ok_and(|m| m.file_type().is_symlink()) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(ended_dir(base)) else {
        return Vec::new();
    };
    let mut markers: Vec<crate::handoff::EndedMarker> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter(|entry| {
            entry.file_type().is_ok_and(|t| t.is_file())
                && entry.metadata().is_ok_and(|m| m.len() <= MAX_MARKER_BYTES)
        })
        .filter_map(|entry| {
            let marker: crate::handoff::EndedMarker =
                serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
            (entry.path() == marker_path(base, &marker)).then_some(marker)
        })
        .collect();
    // Writes prune by age; a machine where no session ended for a week has only this.
    let now = crate::remind_store::now_ns().unwrap_or(0);
    markers.retain(|marker| {
        let fresh = marker_is_fresh(marker, now);
        if !fresh {
            remove_marker(base, marker);
        }
        fresh
    });
    markers.sort_by_key(|marker| marker.ended_at_ns);
    markers
}

/// Whether the session has a local seed file at all, readable or not: only a confirmed
/// absence is `false`.
pub fn seed_file_exists(base: &Path, session: &str) -> bool {
    fs::symlink_metadata(seed_path(base, session))
        .map_or_else(|e| e.kind() != std::io::ErrorKind::NotFound, |_| true)
}

/// Rewrite the session's local seed only when its bytes are still `expected`.
pub fn replace_seed_if_unchanged(base: &Path, session: &str, expected: &[u8], seed: &Seed) {
    if read_seed(base, session).is_some_and(|(_, bytes)| bytes == expected) {
        let _ = write_seed_capped(base, session, seed);
    }
}

/// Remove the session's ended marker only while it still names `event_id`: a session that
/// resumed and ended again meanwhile has a newer one.
pub fn remove_ended_marker_of(base: &Path, session: &str, event_id: &str) -> bool {
    read_ended_marker(base, session).is_some_and(|marker| marker.event_id == event_id)
        && remove_ended_marker(base, session)
}

/// Remove the session's ended marker. Returns whether it removed.
pub fn remove_ended_marker(base: &Path, session: &str) -> bool {
    if fs::symlink_metadata(ended_dir(base)).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    let path = ended_path(base, session);
    fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
        && fs::remove_file(&path).is_ok()
}

/// What one transcript-window read produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowRead {
    /// Complete lines from the first complete line of the last 16 MiB.
    pub lines: Vec<String>,
    /// The read gave up at its bound (`started + bound`), keeping what it had (§3.5).
    pub gave_up: bool,
    /// No usable transcript: absent from the payload, missing, a symlink, or not a regular
    /// file. The previous seed then carries forward unchanged (§3.3).
    pub no_transcript: bool,
}

/// Read the last [`WINDOW_BYTES`] of `transcript`, line by line from the first complete line
/// (the partial first line after a mid-file seek is skipped), giving up once `started` is
/// `bound` in the past and keeping what it has. A transcript that is not a regular file -- a
/// symlink, a FIFO, a device, a missing path, or none at all -- reads as no transcript.
pub fn read_window(transcript: Option<&str>, started: Instant, bound: Duration) -> WindowRead {
    let mut read = WindowRead::default();
    let Some(path) = transcript.filter(|p| !p.is_empty()) else {
        read.no_transcript = true;
        return read;
    };
    let path = Path::new(path);
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            read.no_transcript = true;
            return read;
        }
        Ok(meta) => meta,
        Err(_) => {
            read.no_transcript = true;
            return read;
        }
    };
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => {
            read.no_transcript = true;
            return read;
        }
    };
    let start = meta.len().saturating_sub(WINDOW_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start - 1)).is_err() {
        read.no_transcript = true;
        return read;
    }
    let mut reader = BufReader::new(file);
    if start > 0 {
        // Discard through the first `\n` at or after `start - 1`: when the byte before the
        // window is itself `\n` that discards only that newline and the line beginning
        // exactly at `start` is kept; otherwise it discards the partial first line, so the
        // window still begins at the first complete line.
        if read_line(&mut reader).is_none() {
            return read;
        }
    }
    loop {
        if started.elapsed() >= bound {
            read.gave_up = true;
            break;
        }
        match read_line(&mut reader) {
            Some(line) => read.lines.push(line),
            None => break,
        }
    }
    read
}

/// One `\n`-terminated line as text (lossy: a torn multibyte tail at a window edge is a line
/// that does not parse, not a failed read). `None` at EOF or on a read error.
fn read_line(reader: &mut BufReader<fs::File>) -> Option<String> {
    let mut buf = Vec::new();
    match reader.read_until(b'\n', &mut buf) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if buf.last() == Some(&b'\n') {
                buf.pop();
            }
            Some(String::from_utf8_lossy(&buf).into_owned())
        }
    }
}
