//! `cort zonein` and the after-compact view (#21 §4-§6): the pure renderer behind the brief's
//! `note` section and its `seeded`→`zonein` switch, the liveness states (§5), and the
//! `cort zonein` verb (the same code as `cort wake --source compact` reduced to the note and
//! seeded sections).
//!
//! The board part is an *input* to this renderer, never a call made here: in z3 every live path
//! passes [`BoardView::skipped`], and the seams pass any board result so every degraded/full
//! shape of §4/§12.9 is testable without spawning `aib`. The real `aib pending` call is z4.
//! The transcript scan is likewise an input ([`ScanInput`]) except on the live paths, where
//! [`spawn_scan`]/[`join_scan`] run it on a thread bounded at 1500 ms read / 2500 ms join (§6),
//! started inside `wake()` before the main network read.

use crate::snap_seed::{ItemKind, Note, SeedItem};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The transcript scan's read bound, from the scan thread's start (§6): the same 1500 ms
/// `seed_store::read_window` bound #19's seed thread uses.
pub const SCAN_READ_BOUND: Duration = Duration::from_millis(1_500);
/// Joining the scan thread waits no later than this long after the thread's start (§6), so a
/// partial window's parse finishes before the join gives up.
pub const SCAN_JOIN_BOUND: Duration = Duration::from_millis(2_500);

/// #19's `snap: none` line, named once: the brief and the zonein renderer suppress it under
/// the same words (§4).
pub const SNAP_NONE_LINE: &str = "snap: none for this session yet; run cort snap --item \"<text>\" for work the transcript cannot show";

/// What the transcript scan found for the zonein view: the task ends it saw, by task id to
/// status (`Window.bg_ends`), and how the scan itself ended. `outcome` is `ok`, `timeout`
/// (the read gave up and the lines it read were still used, §4.1 -- or the thread never came
/// back by the join bound and counts as no lines), or `no_path` (no usable transcript).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanInput {
    pub ends: BTreeMap<String, String>,
    pub outcome: &'static str,
}

impl ScanInput {
    pub fn ok(ends: BTreeMap<String, String>) -> ScanInput {
        ScanInput {
            ends,
            outcome: "ok",
        }
    }

    pub fn timeout(ends: BTreeMap<String, String>) -> ScanInput {
        ScanInput {
            ends,
            outcome: "timeout",
        }
    }

    pub fn no_path() -> ScanInput {
        ScanInput {
            ends: BTreeMap::new(),
            outcome: "no_path",
        }
    }
}

/// One board message as the renderer prints it (§4.2): the board's name, the per-board id,
/// the author and the title line, and whether it arrived after the zoneout stamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardMessage {
    pub board: String,
    pub id: String,
    pub author: String,
    pub title: String,
    pub is_new: bool,
}

/// The board part as an input to the pure renderer (§4.2): the outcome word (`ok`, `skipped`,
/// `no_aib`, `exit_2`, `exit_3`, `timeout`, `exit_other`, `bad_json`), the messages it
/// returned, the totals over *all* of them (never just the listed ones, §12.8), whether any
/// board's receipt was null (the `+` mark), and the unavailable reason phrase for the
/// failure lines. In z3 the only live value is [`BoardView::skipped`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardView {
    pub outcome: &'static str,
    pub reason: Option<String>,
    pub pending: usize,
    pub new: usize,
    pub plus: bool,
    pub messages: Vec<BoardMessage>,
}

impl BoardView {
    /// The z3 stand-in (§8 row z3): no board call is made yet. Its full line is
    /// `board: skipped` (the §4.2 failure-line shape) and its degraded segment `board skipped`.
    pub fn skipped() -> BoardView {
        BoardView {
            outcome: "skipped",
            reason: None,
            pending: 0,
            new: 0,
            plus: false,
            messages: Vec::new(),
        }
    }

    /// The phrase inside `unavailable (<reason>)`: the stored reason when there is one, else
    /// the §4.2 wording for the outcome word.
    fn reason_text(&self) -> String {
        if let Some(reason) = &self.reason {
            return reason.clone();
        }
        match self.outcome {
            "no_aib" => "no aib".to_string(),
            "exit_2" => "exit 2: no AIB_NAME, or an aib without pending".to_string(),
            "exit_3" => "exit 3: connection or a board read failed".to_string(),
            "timeout" => "timeout".to_string(),
            "bad_json" => "bad json".to_string(),
            other => other.to_string(),
        }
    }
}

impl Default for BoardView {
    fn default() -> BoardView {
        BoardView::skipped()
    }
}

/// Which side reads a `wake()` run takes (§6): `Live` from `wake::run` (the hook) and the
/// `cort wake` / `cort zonein` CLI entries only -- it starts the scan thread inside `wake()`
/// when the source is compact, the zonein view applies and a project was resolved, and never
/// spawns otherwise. `Provided` from every seam: the scan and board results ride in as
/// inputs and nothing is spawned.
#[derive(Clone, Debug)]
pub enum SideReads {
    Live,
    Provided(ScanInput, BoardView),
}

/// One seed item's liveness state (§5), decided at zonein in §5's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemState {
    Finished(String),
    Running(u64),
    Rewritten,
    Quiet { hhmm: String, path: String },
    Open,
    Wakeup,
}

/// `(bytes, mtime_ns)` of a regular file at `path`, by `symlink_metadata` (a symlink is not
/// a regular file here, §5). `None` when missing or not regular.
fn regular_file_meta(path: &str) -> Option<(u64, i64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let ns = modified.duration_since(UNIX_EPOCH).ok()?;
    Some((meta.len(), i64::try_from(ns.as_nanos()).ok()?))
}

/// Classify one seed item (§5): finished when its end is in the scan's ends; else by its
/// output file against the zoneout baselines -- grown (`running (+N)`), rewritten
/// (mtime later, size not larger), quiet (no change, with the `check: tail` line), or `open`
/// when there is no baseline to compare (no path, or the file missing/not regular at either
/// moment). A wake-up item is outside states 1-4 and keeps its #19 line.
pub fn classify(item: &SeedItem, ends: &BTreeMap<String, String>) -> ItemState {
    if item.kind == ItemKind::Wakeup {
        return ItemState::Wakeup;
    }
    if let Some(status) = ends.get(&item.id) {
        return ItemState::Finished(status.clone());
    }
    let Some(path) = item
        .output_path
        .as_ref()
        .filter(|path| !path.trim().is_empty())
    else {
        return ItemState::Open;
    };
    let Some((bytes, mtime_ns)) = regular_file_meta(path) else {
        return ItemState::Open;
    };
    if let Some(base) = item.zoneout_output_bytes {
        if bytes > base {
            return ItemState::Running(bytes - base);
        }
    }
    if let Some(base_mtime) = item.zoneout_output_mtime_ns {
        if mtime_ns > base_mtime {
            return ItemState::Rewritten;
        }
    }
    if item.zoneout_output_bytes.is_some() && item.zoneout_output_mtime_ns.is_some() {
        return ItemState::Quiet {
            hhmm: crate::snap_seed::local_hhmm(mtime_ns),
            path: path.clone(),
        };
    }
    ItemState::Open
}

/// `(finished, running, quiet, open, wakeups)` over already-classified states (§4's degraded
/// counts; the §7 usage fields), so the renderer's line and the counts share the one stat of
/// each output file instead of classifying twice. Running counts both the grown and the
/// rewritten state.
pub fn counts_from_states(states: &[ItemState]) -> (usize, usize, usize, usize, usize) {
    let (mut finished, mut running, mut quiet, mut open, mut wakeups) = (0, 0, 0, 0, 0);
    for state in states {
        match state {
            ItemState::Finished(_) => finished += 1,
            ItemState::Running(_) | ItemState::Rewritten => running += 1,
            ItemState::Quiet { .. } => quiet += 1,
            ItemState::Open => open += 1,
            ItemState::Wakeup => wakeups += 1,
        }
    }
    (finished, running, quiet, open, wakeups)
}

/// [`counts_from_states`] over items classified against `ends` (each output file statted
/// once, here).
pub fn state_counts(
    items: &[SeedItem],
    ends: &BTreeMap<String, String>,
) -> (usize, usize, usize, usize, usize) {
    let states: Vec<ItemState> = items.iter().map(|item| classify(item, ends)).collect();
    counts_from_states(&states)
}

/// The command a reader runs to see this session's zonein view by hand, quoted as the brief
/// quotes session ids elsewhere.
fn zonein_command(session: &str) -> String {
    format!(
        "cort zonein {}",
        crate::wake::flag_arg("--session", session, "<this session's id>")
    )
}

/// One item's zonein lines (§5), the quiet state's `check:` line following its own.
fn classified_lines(item: &SeedItem, state: &ItemState) -> Vec<String> {
    let text = crate::wake::clean(&item.text);
    match state {
        ItemState::Finished(status) => {
            vec![format!("finished {}: {text}", crate::wake::clean(status))]
        }
        ItemState::Running(growth) => {
            vec![format!(
                "running (output +{growth} bytes since zoneout): {text}"
            )]
        }
        ItemState::Rewritten => {
            vec![format!("running (output rewritten since zoneout): {text}")]
        }
        ItemState::Quiet { hhmm, path } => vec![
            format!("quiet since {hhmm}: {text}"),
            format!("check: tail {}", crate::wake::clean(path)),
        ],
        ItemState::Open => vec![format!("open: {text}")],
        ItemState::Wakeup => vec![format!("- {text}")],
    }
}

/// The board part's degraded segment (§4, §12.9): with a stamp the pending counts carry the
/// `new` part, without one they do not; none pending reads `board 0 pending` in every case.
pub fn board_segment(board: &BoardView, has_stamp: bool) -> String {
    match board.outcome {
        "skipped" => "board skipped".to_string(),
        "ok" => {
            if board.pending == 0 {
                "board 0 pending".to_string()
            } else if has_stamp {
                format!(
                    "board {}{} pending ({} new)",
                    board.pending,
                    if board.plus { "+" } else { "" },
                    board.new
                )
            } else {
                format!(
                    "board {}{} pending",
                    board.pending,
                    if board.plus { "+" } else { "" }
                )
            }
        }
        _ => format!("board unavailable ({})", board.reason_text()),
    }
}

/// The board part's full lines (§4.2): at most 5 message lines, then the total -- except on
/// exit 3, where the unavailable line takes the total's place and the returned messages are
/// still listed. `new` marks and the `(M new)` count appear only with a stamp.
pub fn board_lines(board: &BoardView, has_stamp: bool) -> Vec<String> {
    match board.outcome {
        "skipped" => vec!["board: skipped".to_string()],
        "ok" | "exit_3" => {
            let mut lines: Vec<String> = board
                .messages
                .iter()
                .take(5)
                .map(|message| {
                    let head = format!(
                        "{} #{} {}",
                        crate::wake::clean(&message.board),
                        crate::wake::clean(&message.id),
                        crate::wake::clean(&message.author)
                    );
                    let title = crate::wake::clean(&message.title);
                    if message.is_new && has_stamp {
                        format!("{head} [new] {title}")
                    } else {
                        format!("{head} {title}")
                    }
                })
                .collect();
            if board.outcome == "ok" {
                lines.push(if board.pending == 0 {
                    "board: 0 pending".to_string()
                } else if has_stamp {
                    format!(
                        "board: {}{} pending ({} new)",
                        board.pending,
                        if board.plus { "+" } else { "" },
                        board.new
                    )
                } else {
                    format!(
                        "board: {}{} pending",
                        board.pending,
                        if board.plus { "+" } else { "" }
                    )
                });
            } else {
                lines.push(format!("board: unavailable ({})", board.reason_text()));
            }
            lines
        }
        _ => vec![format!("board: unavailable ({})", board.reason_text())],
    }
}

/// Whether a resolved note carries any text to print (§4): a note object with no texts is no
/// note for display and counting purposes (the writer never produces one).
pub fn has_note(note: Option<&Note>) -> bool {
    note.is_some_and(|note| !note.texts().is_empty())
}

/// The `note` section's full and degraded lines (§4), or both empty when `no_note_line` is
/// `None` and there is no note (resume). The caller decides the no-note line: compact reads
/// `note: none written before this compact`; `cort zonein` with no seed at all reads
/// `note: none`.
pub fn render_note_section(
    note: Option<&Note>,
    session: &str,
    no_note_line: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    if !has_note(note) {
        let lines: Vec<String> = no_note_line.map_or_else(Vec::new, |line| vec![line.to_string()]);
        return (lines.clone(), lines);
    }
    let note = note.expect("has_note");
    let texts = note.texts();
    let mut full = vec![format!(
        "note (written {}):",
        crate::snap_seed::local_hhmm(note.written_at_ns)
    )];
    full.extend(texts.iter().map(|text| crate::wake::clean(text)));
    let first = crate::wake::clean(&texts[0]);
    let rest = texts.len() - 1;
    let degraded = vec![if rest > 0 {
        format!("note: {first} (+{rest} more; {})", zonein_command(session))
    } else {
        format!("note: {first}")
    }];
    (full, degraded)
}

/// Everything [`seeded_section_lines`] branches on (§4): the stamped zonein view, or #19's
/// seeded lines with the no-stamp tail.
pub struct SeededRender<'a> {
    pub items: &'a [SeedItem],
    /// The items came from this machine's local seed file (only then may a no-stamp line
    /// carry its `output:` metadata, as #19's does).
    pub from_local: bool,
    /// The zoneout stamp (`zoned_out_at_ns`); `None` is the no-stamp form.
    pub stamp_ns: Option<i64>,
    pub ends: &'a BTreeMap<String, String>,
    /// The items' states, classified once by the caller so the lines and the §7 counts share
    /// one stat per output file; `None` lets this renderer classify.
    pub states: Option<&'a [ItemState]>,
    pub board: &'a BoardView,
    pub session: &'a str,
    /// The session holds no role: #19's line stays first (§4).
    pub continuing_no_role: bool,
    /// Whether the no-stamp form may print `snap: none` (role held, no note; §4) -- the
    /// caller computes it, since role and note live outside this renderer.
    pub show_snap_none: bool,
    /// `cort zonein` lists every item; the hook's brief caps at 8 (§4, §12.7).
    pub uncapped: bool,
}

/// The seeded section's full and degraded lines for a compact under the zonein gate (§4):
/// with a stamp, the zonein view (header, every item once in its §5 state, the board part);
/// without one, #19's seeded lines, then `during compact: unknown (no zoneout stamp)`, then
/// the board part with no `new` marks.
pub fn seeded_section_lines(render: &SeededRender) -> (Vec<String>, Vec<String>) {
    let cap = if render.uncapped {
        usize::MAX
    } else {
        crate::wake::MAX_SEEDED_LINES
    };
    if let Some(stamp_ns) = render.stamp_ns {
        // One classification pass feeds both the lines and the counts below, so each output
        // file is statted once per render.
        let computed: std::borrow::Cow<[ItemState]> = match render.states {
            Some(states) => std::borrow::Cow::Borrowed(states),
            None => std::borrow::Cow::Owned(
                render
                    .items
                    .iter()
                    .map(|item| classify(item, render.ends))
                    .collect(),
            ),
        };
        let states: &[ItemState] = &computed;
        let mut full = Vec::new();
        if render.continuing_no_role {
            full.push("continuing (no role)".to_string());
        }
        if render.items.is_empty() {
            full.push(format!(
                "zonein (since {}): no open background work at zoneout",
                crate::snap_seed::local_hhmm(stamp_ns)
            ));
        } else {
            full.push(format!(
                "zonein (since {}):",
                crate::snap_seed::local_hhmm(stamp_ns)
            ));
            for (item, state) in render.items.iter().zip(states.iter()).take(cap) {
                full.extend(classified_lines(item, state));
            }
            if render.items.len() > cap {
                full.push(format!(
                    "zonein: {} of {} shown; {}",
                    crate::wake::MAX_SEEDED_LINES,
                    render.items.len(),
                    zonein_command(render.session)
                ));
            }
        }
        full.extend(board_lines(render.board, true));
        let (finished, running, quiet, open, wakeups) = counts_from_states(states);
        let mut degraded = Vec::new();
        if render.continuing_no_role {
            degraded.push("continuing (no role)".to_string());
        }
        degraded.push(format!(
            "zonein: finished {finished}, running {running}, quiet {quiet}, open {open}, wake-ups {wakeups}; {}; {}",
            board_segment(render.board, true),
            zonein_command(render.session)
        ));
        (full, degraded)
    } else {
        // No stamp: #19's seeded lines (the one rendering in `wake`, reused here), then the
        // unknown-during-compact line, then the board part (§4).
        let (mut full, mut degraded) = crate::wake::seeded_items_lines(
            render.items,
            render.from_local,
            render.continuing_no_role,
            render.show_snap_none,
            render.uncapped,
        );
        full.push("during compact: unknown (no zoneout stamp)".to_string());
        degraded.push("during compact: unknown (no zoneout stamp)".to_string());
        full.extend(board_lines(render.board, false));
        degraded.push(board_segment(render.board, false));
        (full, degraded)
    }
}

/// The §7 hook-wake compact fields (§12.11), shared by the usage row and `cort zonein`'s
/// JSON `counts`: a field that does not apply is `None` here and left out of the object,
/// never 0.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZoneinCounts {
    /// `note` 0/1: a resolved note with texts was shown.
    pub note: Option<bool>,
    /// Seconds from the note's `written_at_ns` to now; left out with no note.
    pub note_age_s: Option<i64>,
    pub finished: Option<usize>,
    pub running: Option<usize>,
    pub quiet: Option<usize>,
    pub open: Option<usize>,
    pub wakeups: Option<usize>,
    /// Present only when `board_outcome` is `ok` or `exit_3` (§6's rule, usage row too).
    pub board_pending: Option<usize>,
    pub board_new: Option<usize>,
    pub board_outcome: Option<&'static str>,
    /// Left out when no scan was attempted: no stamp, no seed, or not a compact (§12.11).
    pub scan_outcome: Option<&'static str>,
}

impl ZoneinCounts {
    /// The counts as a JSON object, inapplicable fields left out (§6, §12.11).
    pub fn to_value(&self) -> Value {
        let mut fields = serde_json::Map::new();
        if let Some(note) = self.note {
            fields.insert("note".into(), json!(usize::from(note)));
        }
        if let Some(age) = self.note_age_s {
            fields.insert("note_age_s".into(), json!(age));
        }
        for (key, value) in [
            ("finished", self.finished),
            ("running", self.running),
            ("quiet", self.quiet),
            ("open", self.open),
            ("wakeups", self.wakeups),
            ("board_pending", self.board_pending),
            ("board_new", self.board_new),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), json!(value));
            }
        }
        if let Some(outcome) = self.board_outcome {
            fields.insert("board_outcome".into(), json!(outcome));
        }
        if let Some(outcome) = self.scan_outcome {
            fields.insert("scan_outcome".into(), json!(outcome));
        }
        Value::Object(fields)
    }
}

/// Build the counts for one compact zonein view from states the caller already classified
/// for the renderer's lines (one stat per output file serves both): the item counts ride
/// along only when `states` is present; the board pending/new counts follow §6's rule.
pub fn build_counts_with_states(
    note: Option<&Note>,
    states: Option<&[ItemState]>,
    board: &BoardView,
    scan_outcome: Option<&'static str>,
    now_ns: i128,
) -> ZoneinCounts {
    let shown = has_note(note);
    let (finished, running, quiet, open, wakeups) = match states {
        Some(states) => {
            let counts = counts_from_states(states);
            (
                Some(counts.0),
                Some(counts.1),
                Some(counts.2),
                Some(counts.3),
                Some(counts.4),
            )
        }
        None => (None, None, None, None, None),
    };
    let board_counts = matches!(board.outcome, "ok" | "exit_3");
    ZoneinCounts {
        note: Some(shown),
        note_age_s: shown.then(|| {
            let written = i128::from(note.expect("has_note").written_at_ns);
            i64::try_from(now_ns.saturating_sub(written).max(0) / 1_000_000_000).unwrap_or(i64::MAX)
        }),
        finished,
        running,
        quiet,
        open,
        wakeups,
        board_pending: board_counts.then_some(board.pending),
        board_new: board_counts.then_some(board.new),
        board_outcome: Some(board.outcome),
        scan_outcome,
    }
}

/// [`build_counts_with_states`] for a caller that has items and ends but no classified
/// states yet: the classification happens once, here.
pub fn build_counts(
    note: Option<&Note>,
    items: Option<&[SeedItem]>,
    ends: Option<&BTreeMap<String, String>>,
    board: &BoardView,
    scan_outcome: Option<&'static str>,
    now_ns: i128,
) -> ZoneinCounts {
    let states: Option<Vec<ItemState>> = match (items, ends) {
        (Some(items), Some(ends)) => Some(items.iter().map(|item| classify(item, ends)).collect()),
        _ => None,
    };
    build_counts_with_states(note, states.as_deref(), board, scan_outcome, now_ns)
}

/// Start the transcript scan thread (§6): it reads the window at [`SCAN_READ_BOUND`] from
/// `started` and scans what it read -- a partial read still counts (§4.1) -- then sends the
/// ends and outcome. No path, or a window that reads as no transcript, is `no_path`.
pub(crate) fn spawn_scan(path: Option<String>, started: Instant) -> mpsc::Receiver<ScanInput> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let input = scan_transcript(path.as_deref(), started);
        let _ = tx.send(input);
    });
    rx
}

fn scan_transcript(path: Option<&str>, started: Instant) -> ScanInput {
    scan_transcript_bound(path, started, SCAN_READ_BOUND)
}

fn scan_transcript_bound(path: Option<&str>, started: Instant, bound: Duration) -> ScanInput {
    let Some(path) = path.filter(|path| !path.trim().is_empty()) else {
        return ScanInput::no_path();
    };
    let read = crate::seed_store::read_window(Some(path), started, bound);
    if read.no_transcript {
        return ScanInput::no_path();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    let window = crate::snap_seed::scan(read.lines.iter().map(String::as_str), now);
    if read.gave_up {
        ScanInput::timeout(window.bg_ends)
    } else {
        ScanInput::ok(window.bg_ends)
    }
}

/// Join the scan thread, waiting no later than `started + bound` (§6): a thread not back by
/// then counts as no lines, outcome `timeout`.
pub(crate) fn join_scan(
    rx: &mpsc::Receiver<ScanInput>,
    started: Instant,
    bound: Duration,
) -> ScanInput {
    let remaining = started
        .checked_add(bound)
        .map_or(Duration::ZERO, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
    match rx.recv_timeout(remaining) {
        Ok(input) => input,
        Err(_) => ScanInput::timeout(BTreeMap::new()),
    }
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

/// One `cort zonein` call, as parsed by `main.rs`. `session` is raw (the env default already
/// applied by the caller); it is normalized here before any local path is built (§12.4).
#[derive(Clone, Debug)]
pub struct Input {
    pub session: Option<String>,
    pub root: PathBuf,
}

/// What `cort zonein` prints: the note and seeded sections' lines, and the §7 counts.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub session: String,
    pub lines: Vec<String>,
    pub counts: ZoneinCounts,
}

impl Outcome {
    /// The `-f json` payload (§6): `{"session", "lines": [...], "counts": {...}}`, with
    /// inapplicable count fields left out.
    pub fn payload(&self) -> Value {
        json!({
            "session": self.session,
            "lines": self.lines,
            "counts": self.counts.to_value(),
        })
    }

    /// The `-f lean` output: the lines, nothing else.
    pub fn render_lean(&self) -> String {
        let mut out = self.lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }
}

/// Run `cort zonein` (§6, §12.7): the same read `cort wake` does, reduced to the note and
/// seeded sections, read-only (it never claims, renews or releases a lease and never runs
/// probes -- `wake`'s zonein-only mode). When the database is absent or the read fails it
/// prints from the local file alone, then `roles: unavailable (<failure_outcome word>)`,
/// role unknown, and still exits 0 through its caller. The board part in z3 is `skipped`
/// on every path.
pub fn run(input: &Input) -> Result<Outcome, String> {
    let session =
        crate::handoff::normalize_identity("session", input.session.as_deref().unwrap_or(""))?;
    // Database absent vs failed (§12.7): only Ok(None)/NoProject are absent; a config
    // error or a failed project read counts as the read failing, as `cort zoneout` reads it.
    let absent_or_failed = match crate::memory_store::session_config() {
        Ok(Some(_)) => None,
        Ok(None) => Some("not_configured".to_string()),
        Err(_) => Some("failed".to_string()),
    }
    .or_else(
        || match crate::memory_store::session_project_ids(&input.root) {
            Ok(_) => None,
            Err(crate::memory_store::SessionProjectError::NoProject) => {
                Some("no_project".to_string())
            }
            Err(crate::memory_store::SessionProjectError::Failed(_)) => Some("failed".to_string()),
        },
    );
    if let Some(word) = absent_or_failed {
        return Ok(degraded(session, &word));
    }
    let (url, token) = crate::memory_store::session_config()
        .ok()
        .flatten()
        .expect("config was Some above");
    let ledger = match crate::zoneout::ledger_for(&url, &token) {
        Ok(ledger) => ledger,
        Err(_) => return Ok(degraded(session, "failed")),
    };
    match crate::wake::run_cli_zonein_with(
        &ledger,
        &input.root,
        &session,
        Some(crate::data_dir::data_dir()),
    ) {
        Ok(cli) => {
            let lines = cli
                .result
                .text
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            Ok(Outcome {
                session,
                lines,
                counts: cli.result.zonein.clone().unwrap_or_default(),
            })
        }
        Err(error) => Ok(degraded(session, crate::wake::failure_outcome(&error))),
    }
}

/// The database-absent/failed rendering (§12.7): the local file alone, role unknown (so
/// neither `continuing (no role)` nor `snap: none` prints), the scan still run against the
/// stored transcript path when a stamp is present, then the one `roles:` line.
fn degraded(session: String, word: &str) -> Outcome {
    let board = BoardView::skipped();
    let local = crate::seed_store::read_seed(&crate::data_dir::data_dir(), &session)
        .map(|(seed, _bytes)| seed);
    let roles_line = format!("roles: unavailable ({word})");
    match local {
        None => {
            let mut lines = vec![
                "note: none".to_string(),
                "zonein: no seed for this session".to_string(),
            ];
            lines.extend(board_lines(&board, false));
            lines.push(roles_line);
            Outcome {
                session,
                lines,
                counts: build_counts(None, None, None, &board, None, now_ns()),
            }
        }
        Some(seed) => {
            let scan = match seed.zoned_out_at_ns {
                Some(_) => {
                    let started = Instant::now();
                    let rx = spawn_scan(seed.transcript_path.clone(), started);
                    join_scan(&rx, started, SCAN_JOIN_BOUND)
                }
                None => ScanInput::default(),
            };
            let (note_full, _) = render_note_section(
                seed.note.as_ref(),
                &session,
                Some("note: none written before this compact"),
            );
            // One classification pass serves the rendered lines and the counts alike.
            let stamped = seed.zoned_out_at_ns.is_some();
            let states: Option<Vec<ItemState>> = stamped.then(|| {
                seed.items
                    .iter()
                    .map(|item| classify(item, &scan.ends))
                    .collect()
            });
            let (seeded_full, _) = seeded_section_lines(&SeededRender {
                items: &seed.items,
                from_local: true,
                stamp_ns: seed.zoned_out_at_ns,
                ends: &scan.ends,
                states: states.as_deref(),
                board: &board,
                session: &session,
                continuing_no_role: false,
                show_snap_none: false,
                uncapped: true,
            });
            let mut lines = note_full;
            lines.extend(seeded_full);
            lines.push(roles_line);
            Outcome {
                session,
                lines,
                counts: build_counts_with_states(
                    seed.note.as_ref(),
                    states.as_deref(),
                    &board,
                    stamped.then_some(scan.outcome),
                    now_ns(),
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_scan_that_never_answers_times_out_with_no_ends() {
        let (tx, rx) = mpsc::channel::<ScanInput>();
        // The thread never sends; the zero bound has already expired at the join.
        let input = join_scan(&rx, Instant::now(), Duration::ZERO);
        assert_eq!(input, ScanInput::timeout(BTreeMap::new()));
        drop(tx);
    }

    #[test]
    fn join_scan_returns_the_scan_that_arrived() {
        let (tx, rx) = mpsc::channel::<ScanInput>();
        let mut ends = BTreeMap::new();
        ends.insert("b0alpha".to_string(), "completed".to_string());
        tx.send(ScanInput::ok(ends.clone())).unwrap();
        let input = join_scan(&rx, Instant::now(), Duration::from_secs(5));
        assert_eq!(input, ScanInput::ok(ends));
    }

    fn transcript_file(name: &str) -> PathBuf {
        let line = serde_json::json!({
            "type": "user",
            "origin": {"kind": "task-notification"},
            "promptSource": "system",
            "message": {"role": "user", "content":
                "<task-notification><task-id>b0alpha</task-id><status>completed</status></task-notification>"},
        });
        let path = std::env::temp_dir().join(format!(
            "cort-zonein-unit-{}-{name}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, format!("{line}\n")).unwrap();
        path
    }

    #[test]
    fn a_read_that_gave_up_maps_to_timeout() {
        let path = transcript_file("gave-up");
        // A zero bound expires before the first line, so `read_window` gave up.
        let input = scan_transcript_bound(path.to_str(), Instant::now(), Duration::ZERO);
        let _ = std::fs::remove_file(&path);
        assert_eq!(input.outcome, "timeout", "{input:?}");
        assert!(input.ends.is_empty(), "{input:?}");
    }

    #[test]
    fn a_read_within_its_bound_scans_the_transcript() {
        let path = transcript_file("ok");
        let input = scan_transcript_bound(path.to_str(), Instant::now(), Duration::from_secs(5));
        let _ = std::fs::remove_file(&path);
        assert_eq!(input.outcome, "ok", "{input:?}");
        assert_eq!(
            input.ends.get("b0alpha").map(String::as_str),
            Some("completed")
        );
    }

    #[test]
    fn no_transcript_path_is_no_path() {
        assert_eq!(
            scan_transcript_bound(None, Instant::now(), Duration::from_secs(5)),
            ScanInput::no_path()
        );
        assert_eq!(
            scan_transcript_bound(Some("  "), Instant::now(), Duration::from_secs(5)),
            ScanInput::no_path()
        );
    }
}
