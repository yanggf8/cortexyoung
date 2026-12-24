//! `cort zonein` and the after-compact view (#21 §4-§6): the pure renderer behind the brief's
//! `note` section and its `seeded`→`zonein` switch, the liveness states (§5), and the
//! `cort zonein` verb (the same code as `cort wake --source compact` reduced to the note and
//! seeded sections).
//!
//! The board part is an input to the pure renderer. Live paths run `aib pending` and
//! `aib dispatch list` (#32 part 2: one identity, one section, both at the same time)
//! under a configurable bound; seams pass the results so every degraded/full shape is
//! testable without spawning `aib`.
//! The transcript scan is likewise an input ([`ScanInput`]) except on the live paths, where
//! [`spawn_scan`]/[`join_scan`] run it on a thread bounded at 1500 ms read / 2500 ms join (§6),
//! started inside `wake()` before the main network read.

use crate::snap_seed::{ItemKind, Note, SeedItem};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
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

/// The manual `cort zonein` no-seed line: one bare line used to cover a seed that never
/// existed, one belonging to another project root, and one already settled (removed) when
/// the session ended, so it read as lost data. It names the seeds directory it looked
/// under and the transcript summary that still carries a pre-compact note. Manual verb
/// only: the hook brief keeps its own no-seed forms (`note: none written before this
/// compact` on compact, nothing on resume) and never prints this line.
pub fn no_seed_line(base: Option<&Path>) -> String {
    let under = base.map_or_else(String::new, |base| {
        format!(
            " under {}",
            crate::wake::clean(&crate::seed_store::seed_dir(base).display().to_string())
        )
    });
    format!(
        "zonein: no local seed for this session{under} — the seed may belong to another \
         project root (re-run with that project's --root or from that project) or may \
         already have been settled when the session ended; a note written before a \
         compact is preserved in the compact summary in the session transcript"
    )
}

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

/// One board message as the renderer prints it (§4.2, #32 §4): the board's name, the
/// per-board id, the author and the title line, whether it arrived after the zoneout
/// stamp, its `created_at` (milliseconds) for the line's local `MM-DD HH:MM`, and what
/// its leading `To:` header said -- one of our names, or a broadcast (`all`, `*`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardMessage {
    pub board: String,
    pub id: String,
    pub author: String,
    pub title: String,
    pub is_new: bool,
    pub created_ms: i64,
    pub to_you: bool,
    pub broadcast: bool,
}

/// One listed dispatch line (#32 part 2, spec
/// `2026-12-18-wake-dispatch-state-design.md` §3): one row, or several rows of one
/// message whose states agree (`each`) merged into one line -- the merged line takes
/// the oldest time and every acceptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchLine {
    pub board: String,
    pub id: String,
    /// `accepted` (a row of ours) or `open`.
    pub state: &'static str,
    /// The acceptor(s), one per merged row, comma-joined in the line; empty for `open`.
    pub assignees: Vec<String>,
    /// `accepted_at` (an accepted row) or `marked_at` (an open one), the oldest of the
    /// merged rows; `None` prints `unknown time`.
    pub at_ms: Option<i64>,
    /// The message's author, for the open line.
    pub author: String,
    pub title: String,
    /// A row already named `<board> #<id>` in an item this brief displays keeps its line
    /// without the title, ending `(item above)` (#32 part 2 §3): the state is the new
    /// fact. Set by [`mark_dispatch_named_in_items`].
    pub named_in_item: bool,
}

/// The dispatch part as an input to the pure renderer (#32 part 2 §3, §4): the outcome
/// word (`ok`, `skipped`, `no_aib`, `exit_2`, `exit_3`, `exit_4`, `exit_other`,
/// `timeout`, `bad_json`), the counts over **all** rows (accepted by you, open, taken
/// by others -- an accepted row of another name or no assignee), whether the read was
/// incomplete (`truncated: true`, or a row missing a field its line needs -- the `+`
/// mark, never a smaller total), and the listed lines, at most 5, merged and ordered.
/// The counts are lower bounds, never the whole picture, unless `plus` is false. The
/// names are the same `pending` call's (one identity, §2): the lines' totals name them,
/// so the view carries none of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchView {
    pub outcome: &'static str,
    pub accepted_by_you: usize,
    pub open: usize,
    pub by_others: usize,
    pub plus: bool,
    pub lines: Vec<DispatchLine>,
}

impl DispatchView {
    /// No dispatch call was made (the board made none either: headless, an identity
    /// conflict, no usable name, or a seam). Nothing prints.
    pub fn skipped() -> DispatchView {
        DispatchView {
            outcome: "skipped",
            accepted_by_you: 0,
            open: 0,
            by_others: 0,
            plus: false,
            lines: Vec::new(),
        }
    }

    /// The phrase inside `unknown (<reason>)` (#32 part 2 §3): the closed reason
    /// vocabulary. An exit code outside 0-4 and an unusable answer both read
    /// `bad answer`.
    fn reason_text(&self) -> &'static str {
        match self.outcome {
            "timeout" => "timeout",
            "no_aib" => "aib missing",
            "exit_2" => "aib too old",
            "exit_4" => "board server too old",
            "exit_3" => "connection failed",
            _ => "bad answer",
        }
    }
}

impl Default for DispatchView {
    fn default() -> DispatchView {
        DispatchView::skipped()
    }
}

/// The board part as an input to the pure renderer (§4.2, #32 §4): the outcome word
/// (`ok`, `skipped`, `conflict`, `no_aib`, `exit_2`, `exit_3`, `timeout`, `exit_other`,
/// `bad_json`), the reader's names and their basis, the messages it returned, the totals
/// over *all* of them (never just the listed ones, §12.8), how many were suppressed as
/// already named in the brief's items, whether the read was incomplete (any board's
/// receipt null, or `truncated: true` -- the `+` mark), the unavailable reason phrase
/// for the failure lines, the conflict candidates when the identity conflicted, and
/// the dispatch part that rides inside the same section (#32 part 2): the second
/// `aib dispatch list` call's view, `skipped` when no call was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardView {
    pub outcome: &'static str,
    pub reason: Option<String>,
    /// The reader's names as the call's `--to` list and the total line name them; empty
    /// when no identity was resolved (the pure seam without one).
    pub names: Vec<String>,
    /// The basis word beside the total (`board_identity`'s `BASIS_*`).
    pub basis: &'static str,
    pub pending: usize,
    pub new: usize,
    /// Messages over all boards whose leading `To:` header names one of our names.
    pub to_you: usize,
    pub plus: bool,
    /// Messages not listed because the brief's items already name them (#32 §4).
    pub already: usize,
    pub messages: Vec<BoardMessage>,
    pub conflict: Vec<crate::board_identity::BoardConflict>,
    /// The dispatch state beside the mail (#32 part 2): skipped when no call was made.
    pub dispatch: DispatchView,
    /// This session's squad from claudecat (#38): skipped when no call was made.
    pub squad: SquadView,
}

impl BoardView {
    /// No board call was made. Its full line is
    /// `board: skipped` (the §4.2 failure-line shape) and its degraded segment `board skipped`.
    /// No dispatch call was made either (#32 part 2: one identity, one gate).
    pub fn skipped() -> BoardView {
        BoardView {
            outcome: "skipped",
            reason: None,
            names: Vec::new(),
            basis: "",
            pending: 0,
            new: 0,
            to_you: 0,
            plus: false,
            already: 0,
            messages: Vec::new(),
            conflict: Vec::new(),
            dispatch: DispatchView::skipped(),
            squad: SquadView::skipped(),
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

    /// The first valid name, as the total line and `--reader` use it.
    fn first_name(&self) -> Option<&str> {
        self.names
            .iter()
            .map(String::as_str)
            .find(|name| crate::board_identity::valid_name(name))
    }

    /// The manual command a failure names (#32 §4): validated names only.
    fn manual_command(&self) -> Option<String> {
        let names: Vec<&str> = self
            .names
            .iter()
            .map(String::as_str)
            .filter(|name| crate::board_identity::valid_name(name))
            .collect();
        let reader = *names.first()?;
        Some(format!(
            "aib pending --all-boards --to {} --reader {}",
            names.join(","),
            reader
        ))
    }

    /// `pending unknown, check: <command>` when the names can build one.
    fn check_clause(&self) -> String {
        self.manual_command().map_or_else(String::new, |command| {
            format!("; pending unknown, check: {command}")
        })
    }

    /// The one-line total (without the `board: ` prefix; the degraded segment and the full
    /// line share it), #32 §4: `18 pending for cortred (4 to you; <basis>)`, the `(M new)`
    /// mark kept with a stamp and the `+` for an incomplete read; a name-less view keeps
    /// the pre-#32 shape. Nothing found on an incomplete read never reads `0 pending`.
    fn total_text(&self, has_stamp: bool) -> String {
        let plus = if self.plus { "+" } else { "" };
        if self.pending == 0 && self.plus {
            return match self.first_name() {
                Some(name) => format!("none found for {name}, older messages not checked"),
                None => "none found, older messages not checked".to_string(),
            };
        }
        match self.first_name() {
            Some(name) => {
                let mut details = format!("{} to you", self.to_you);
                if has_stamp {
                    details.push_str(&format!(", {} new", self.new));
                }
                format!(
                    "{}{} pending for {} ({}; {}){}",
                    self.pending,
                    plus,
                    crate::wake::clean(name),
                    details,
                    crate::wake::clean(self.basis),
                    self.already_suffix()
                )
            }
            None => {
                let new = if has_stamp && self.pending > 0 {
                    format!(" ({} new)", self.new)
                } else {
                    String::new()
                };
                format!(
                    "{}{} pending{}{}",
                    self.pending,
                    plus,
                    new,
                    self.already_suffix()
                )
            }
        }
    }

    fn already_suffix(&self) -> String {
        if self.already > 0 {
            format!(", {} already in the items above", self.already)
        } else {
            String::new()
        }
    }

    /// The conflict line's body after `identity conflict: ` (#32 §2).
    fn conflict_text(&self) -> String {
        let candidates = self
            .conflict
            .iter()
            .map(|candidate| {
                format!(
                    "{} ({}, {})",
                    crate::wake::clean(&candidate.name),
                    crate::wake::clean(&candidate.source),
                    crate::wake::clean(&candidate.dir)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{candidates}; start from the matching project, or correct AIB_NAME or the claudecat registration"
        )
    }
}

impl Default for BoardView {
    fn default() -> BoardView {
        BoardView::skipped()
    }
}

/// Which side reads a `wake()` run takes (§6): `Live` from `wake::run` (the hook) and the
/// `cort wake` / `cort zonein` CLI entries only -- it starts the scan thread on compact
/// under the zonein gate and the board thread for every source (#32 §3). `Provided` from
/// every seam: the scan and board results ride in as inputs and nothing is spawned. The
/// `BoardView` carries the reader's names since #32; this is a per-call test seam, never
/// stored, so the size difference between the variants costs nothing.
#[allow(clippy::large_enum_variant)]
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

/// The board part's degraded segment (§4, §12.9, #32 §4): the one-line total, or the
/// conflict / no-name / unavailable shape, with the dispatch part's one-line form after
/// it (#32 part 2 §3).
pub fn board_segment(board: &BoardView, has_stamp: bool) -> String {
    let segment = match board.outcome {
        "skipped" => "board skipped".to_string(),
        "conflict" => format!(
            "board not read, identity conflict: {}",
            board.conflict_text()
        ),
        "no_name" => "board not read, no usable board name; set AIB_NAME".to_string(),
        "ok" => format!("board {}", board.total_text(has_stamp)),
        _ => format!(
            "board unavailable ({}){}",
            board.reason_text(),
            board.check_clause()
        ),
    };
    // ` · dispatches 1 accepted by you, 2 open` or ` · dispatches unknown (<reason>)`
    // rides after the board segment (#32 part 2 §3); nothing when no call was made.
    match dispatch_segment_text(board) {
        Some(dispatch) => format!("{segment} · {dispatch}"),
        None => segment,
    }
}

/// The dispatch part's degraded one-line form (#32 part 2 §3): `dispatches 1 accepted
/// by you, 2 open` (each number with `+` when the read was incomplete), the zero and
/// none-found shapes, or `dispatches unknown (<reason>)` -- never a zero for an
/// unknown. `None` when no call was made.
fn dispatch_segment_text(board: &BoardView) -> Option<String> {
    let dispatch = &board.dispatch;
    if dispatch.outcome == "skipped" {
        return None;
    }
    if dispatch.outcome != "ok" {
        return Some(format!("dispatches unknown ({})", dispatch.reason_text()));
    }
    let found = dispatch.accepted_by_you + dispatch.open + dispatch.by_others;
    let mark = |count: usize| {
        if dispatch.plus {
            format!("{count}+")
        } else {
            count.to_string()
        }
    };
    Some(if found == 0 && dispatch.plus {
        "dispatches none found, more not checked".to_string()
    } else if found == 0 {
        "dispatches none open or accepted".to_string()
    } else {
        format!(
            "dispatches {} accepted by you, {} open",
            mark(dispatch.accepted_by_you),
            mark(dispatch.open)
        )
    })
}

/// One message's local `MM-DD HH:MM` from its `created_at` milliseconds (#32 §4).
fn mmdd_hhmm(created_ms: i64) -> String {
    match crate::remind_snapshot::local_parts(i128::from(created_ms) * 1_000_000) {
        Some((date, time)) => format!("{} {}", date.get(5..).unwrap_or(date.as_str()), time),
        None => "unknown time".to_string(),
    }
}

/// The board part's full lines (§4.2, #32 §4): at most 5 message lines -- to-you mail
/// first, then broadcasts, newest first in each group -- each carrying its local
/// `MM-DD HH:MM` and `[to you]` for the first group, then the total -- except on exit 3,
/// where the unavailable line takes the total's place and the returned messages are
/// still listed. The dispatch part follows with its own outcome (#32 part 2 §3): one
/// call failing leaves the other's lines intact, and its lines and total replace the
/// fixed `accepted or unfinished dispatches` line part 1 carried. `new` marks and the
/// `(M new)` count appear only with a stamp (never on the dispatch part: it carries no
/// new marks, only state).
pub fn board_lines(board: &BoardView, has_stamp: bool) -> Vec<String> {
    let mut lines: Vec<String> = squad_line(&board.squad).into_iter().collect();
    lines.extend(mail_lines(board, has_stamp));
    lines
}

fn mail_lines(board: &BoardView, has_stamp: bool) -> Vec<String> {
    let mut lines = match board.outcome {
        "skipped" => return vec!["board: skipped".to_string()],
        "conflict" => {
            return vec![format!(
                "board: not read, identity conflict: {}",
                board.conflict_text()
            )]
        }
        "no_name" => return vec!["board: not read, no usable board name; set AIB_NAME".to_string()],
        "ok" | "exit_3" => {
            let mut lines: Vec<String> = board
                .messages
                .iter()
                .take(5)
                .map(|message| {
                    let mut head = format!(
                        "{} #{} {} {}",
                        crate::wake::clean(&message.board),
                        crate::wake::clean(&message.id),
                        mmdd_hhmm(message.created_ms),
                        crate::wake::clean(&message.author)
                    );
                    if message.to_you {
                        head.push_str(" [to you]");
                    }
                    if message.is_new && has_stamp {
                        head.push_str(" [new]");
                    }
                    format!("{head} {}", crate::wake::clean(&message.title))
                })
                .collect();
            if board.outcome == "ok" {
                lines.push(format!("board: {}", board.total_text(has_stamp)));
            } else {
                lines.push(format!(
                    "board: unavailable ({}){}",
                    board.reason_text(),
                    board.check_clause()
                ));
            }
            lines
        }
        _ => vec![format!(
            "board: unavailable ({}){}",
            board.reason_text(),
            board.check_clause()
        )],
    };
    lines.extend(dispatch_lines(board));
    lines
}

/// One dispatch row's time as the line prints it: its local `MM-DD HH:MM`, or
/// `unknown time` when the field the line sorts by is missing (#32 part 2 §3).
fn maybe_mmdd_hhmm(at_ms: Option<i64>) -> String {
    at_ms.map_or_else(|| "unknown time".to_string(), mmdd_hhmm)
}

/// One dispatch line as the brief prints it (#32 part 2 §3):
/// `claude-code #10527 accepted by cortred 12-18 00:20: <title>` or
/// `claude-code #10530 open since 12-18 00:31 from ainews@nuc11i5: <title>`. A row
/// already named in an item keeps its line without the title, ending `(item above)`.
fn dispatch_line_text(line: &DispatchLine) -> String {
    let head = format!(
        "{} #{} ",
        crate::wake::clean(&line.board),
        crate::wake::clean(&line.id)
    );
    let title = crate::wake::clean(&line.title);
    match line.state {
        "accepted" => {
            let assignees = crate::wake::clean(&line.assignees.join(","));
            let head = format!(
                "{head}accepted by {assignees} {}",
                maybe_mmdd_hhmm(line.at_ms)
            );
            if line.named_in_item {
                format!("{head} (item above)")
            } else {
                format!("{head}: {title}")
            }
        }
        _ => {
            let author = crate::wake::clean(&line.author);
            let head = format!(
                "{head}open since {} from {author}",
                maybe_mmdd_hhmm(line.at_ms)
            );
            if line.named_in_item {
                format!("{head} (item above)")
            } else {
                format!("{head}: {title}")
            }
        }
    }
}

/// The manual command a dispatch failure names (#32 part 2 §3): validated names only,
/// the same rule as the mail failure's.
fn dispatch_check_clause(board: &BoardView) -> String {
    let names: Vec<&str> = board
        .names
        .iter()
        .map(String::as_str)
        .filter(|name| crate::board_identity::valid_name(name))
        .collect();
    let Some(reader) = names.first() else {
        return String::new();
    };
    format!(
        ", check: aib dispatch list --all-boards --to {} --reader {}",
        names.join(","),
        reader
    )
}

/// The dispatch total line (#32 part 2 §3): `dispatches: 1 accepted by you, 2 open,
/// 3 taken by others; read one: aib show <board> <id>`. Zero:
/// `dispatches: none open or accepted for cortred,cort (only marked messages count)`.
/// `truncated: true` gains `+` on every number, and an incomplete read with nothing
/// found says `dispatches: none found for <names>, more not checked`, never a zero.
fn dispatch_total_text(dispatch: &DispatchView, names: &[String]) -> String {
    let valid: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| crate::board_identity::valid_name(name))
        .collect();
    let joined = valid.join(",");
    let found = dispatch.accepted_by_you + dispatch.open + dispatch.by_others;
    let mark = |count: usize| {
        if dispatch.plus {
            format!("{count}+")
        } else {
            count.to_string()
        }
    };
    if found == 0 {
        if dispatch.plus {
            return match valid.first() {
                Some(_) => format!("dispatches: none found for {joined}, more not checked"),
                None => "dispatches: none found, more not checked".to_string(),
            };
        }
        return match valid.first() {
            Some(_) => {
                format!(
                    "dispatches: none open or accepted for {joined} (only marked messages count)"
                )
            }
            None => "dispatches: none open or accepted (only marked messages count)".to_string(),
        };
    }
    format!(
        "dispatches: {} accepted by you, {} open, {} taken by others; read one: aib show <board> <id>",
        mark(dispatch.accepted_by_you),
        mark(dispatch.open),
        mark(dispatch.by_others)
    )
}

/// The dispatch part's lines (#32 part 2 §3): after the mail lines and the mail total,
/// at most 5 dispatch lines, then the total -- or one
/// `dispatches: unknown (<reason>), check: …` line, never zero, never "none". Empty
/// when no dispatch call was made (a skipped board made none either).
fn dispatch_lines(board: &BoardView) -> Vec<String> {
    let dispatch = &board.dispatch;
    if dispatch.outcome == "skipped" {
        return Vec::new();
    }
    if dispatch.outcome != "ok" {
        return vec![format!(
            "dispatches: unknown ({}){}",
            dispatch.reason_text(),
            dispatch_check_clause(board)
        )];
    }
    let mut lines: Vec<String> = dispatch.lines.iter().map(dispatch_line_text).collect();
    lines.push(dispatch_total_text(dispatch, &board.names));
    lines
}

/// Drop messages the brief's items already name (#32 §4): a message named as
/// `<board> #<id>` or `<board>#<id>` in an item this brief **displays** (the capped
/// seed and handoff item lines, never the whole seed) is not listed again, and the total
/// adds `, N already in the items above`. The id match ends at a non-digit; a bare `#id`
/// never matches (it may be an issue number). Totals keep counting every message.
pub fn mark_already_listed(board: &mut BoardView, texts: &[String]) {
    let mut already = 0usize;
    board.messages.retain(|message| {
        let named = texts
            .iter()
            .any(|text| text_names_message(text, &message.board, &message.id));
        if named {
            already += 1;
        }
        !named
    });
    board.already = already;
}

/// Whether `text` names `<board> #<id>` (or without the space): the board name must
/// start at a token boundary (the character before it absent, or not one of
/// `[A-Za-z0-9-_.@]` -- `devops #42` does not name `ops`) and the id must end at a
/// non-digit. `match_indices` yields char boundaries only, so no slice here can land
/// inside a multibyte character.
fn text_names_message(text: &str, board: &str, id: &str) -> bool {
    for separator in [" #", "#"] {
        let needle = format!("{board}{separator}{id}");
        for (start, _) in text.match_indices(&needle) {
            let before_ok = text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !crate::board_identity::valid_name_char(c));
            let after_ok = text[start + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_digit());
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// A message listed as a dispatch is not also listed as unread mail (#32 part 2 §3):
/// the mail total still counts it. Only the **listed** dispatch lines (at most 5)
/// suppress a mail message -- a row that is counted but not listed keeps its mail
/// listing -- and the drop is display-only: `pending`, `to_you` and `already` do not
/// move.
pub fn mark_dispatch_listed(board: &mut BoardView) {
    let listed: Vec<(String, String)> = board
        .dispatch
        .lines
        .iter()
        .map(|line| (line.board.clone(), line.id.clone()))
        .collect();
    if listed.is_empty() {
        return;
    }
    board.messages.retain(|message| {
        !listed
            .iter()
            .any(|(board, id)| *board == message.board && *id == message.id)
    });
}

/// One dispatch line already named `<board> #<id>` in an item the brief displays keeps
/// its line without the title, ending `(item above)` (#32 part 2 §3): the state is the
/// new fact. The match is the same token-boundary rule as the mail dedup
/// ([`text_names_message`]), and it only marks -- the mail-side rule is what drops.
pub fn mark_dispatch_named_in_items(dispatch: &mut DispatchView, texts: &[String]) {
    for line in &mut dispatch.lines {
        line.named_in_item = texts
            .iter()
            .any(|text| text_names_message(text, &line.board, &line.id));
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
    /// The dispatch call's outcome word (#32 part 2 §4), present as the board's is --
    /// `skipped` when no call was made.
    pub dispatch_outcome: Option<&'static str>,
    /// Present only when `dispatch_outcome` is `ok` (the call answered): the open count,
    /// and the accepted-**by-you** count (the reader's own in-progress work), as the
    /// usage row's `dispatch_open` / `dispatch_accepted`.
    pub dispatch_open: Option<usize>,
    pub dispatch_accepted: Option<usize>,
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
            ("dispatch_open", self.dispatch_open),
            ("dispatch_accepted", self.dispatch_accepted),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), json!(value));
            }
        }
        if let Some(outcome) = self.board_outcome {
            fields.insert("board_outcome".into(), json!(outcome));
        }
        if let Some(outcome) = self.dispatch_outcome {
            fields.insert("dispatch_outcome".into(), json!(outcome));
        }
        if let Some(outcome) = self.scan_outcome {
            fields.insert("scan_outcome".into(), json!(outcome));
        }
        Value::Object(fields)
    }
}

/// Build the counts for one compact zonein view from states the caller already classified
/// for the renderer's lines (one stat per output file serves both): the item counts ride
/// along only when `states` is present; the board pending/new counts follow §6's rule, and
/// the dispatch counts are the view's own (#32 part 2 §4: counts when the call answered).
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
    let dispatch_counts = board.dispatch.outcome == "ok";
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
        dispatch_open: dispatch_counts.then_some(board.dispatch.open),
        dispatch_accepted: dispatch_counts.then_some(board.dispatch.accepted_by_you),
        dispatch_outcome: Some(board.dispatch.outcome),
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

// ---------------------------------------------------------------------------
// The board (§4.2): one `aib pending` child, its kill slot, and the reading of its answer.
// ---------------------------------------------------------------------------

/// The board default follows NUC #8734's fleet readings (spec §4.2).
pub const BOARD_DEFAULT_BOUND: Duration = Duration::from_secs(4);
/// A manual call has no watchdog, so even an enormous setting has a fixed ceiling.
pub const BOARD_MANUAL_CAP: Duration = Duration::from_secs(10);
/// Two end waits (reap and pipe), two polls (deadline and reap overshoot), the
/// 300 ms join margin, and wake's existing 700 ms brief reserve: 2010 ms total.
pub const BOARD_FINISH_RESERVE: Duration =
    BOARD_JOIN_GRACE.saturating_add(crate::wake::WAKE_PROBE_RESERVE);

/// Resolve the configured text against time left, leaving cleanup and brief time intact.
/// Less than 100 ms of useful work is not worth starting a process.
pub fn board_timeout(configured: Option<&str>, time_left: Duration) -> Option<Duration> {
    let configured = configured
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(BOARD_DEFAULT_BOUND);
    let bound = configured
        .min(BOARD_MANUAL_CAP)
        .min(time_left.saturating_sub(BOARD_FINISH_RESERVE));
    (bound >= Duration::from_millis(100)).then_some(bound)
}
/// How much of `aib`'s stdout is kept. Past it the read is drained and counts as `bad json`.
pub const BOARD_OUTPUT_CAP: usize = 1024 * 1024;
/// Reap + pipe waits, both poll overshoots, then the original 300 ms reporting margin.
const BOARD_JOIN_GRACE: Duration = BOARD_END_GRACE
    .saturating_mul(2)
    .saturating_add(BOARD_POLL.saturating_mul(2))
    .saturating_add(Duration::from_millis(300));
const BOARD_POLL: Duration = Duration::from_millis(5);
/// How long a finished child's stdout, and a killed child's reap, are waited for.
const BOARD_END_GRACE: Duration = Duration::from_millis(500);
const TITLE_BYTES: usize = 80;

/// The one place that knows whether a board child exists. The spawn happens while the lock
/// is held and the reap clears `pgid` under it, so a canceller never meets a child the slot
/// does not know, nor signals a group that was already reaped.
#[derive(Debug, Default)]
pub struct BoardSlot {
    pub cancelled: bool,
    pub pgid: Option<i32>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stop a board call: no spawn from now on, and the running group, if any, is killed.
pub fn cancel_board(slot: &Mutex<BoardSlot>) {
    let mut held = locked(slot);
    held.cancelled = true;
    if let Some(pgid) = held.pgid.take() {
        crate::probe::kill_group(pgid as u32);
    }
}

struct ActiveBoard {
    /// The watchdog fired: a call registered from now on starts cancelled.
    ended: bool,
    pending: Option<Arc<Mutex<BoardSlot>>>,
    dispatch: Option<Arc<Mutex<BoardSlot>>>,
    /// The squad call (#38), beside the two board calls under the same deadline.
    squad: Option<Arc<Mutex<BoardSlot>>>,
}

/// The live board calls' slots, for the `hook-wake` watchdog: both children's, never
/// the probes' -- the two run together, and every end of the run kills both groups
/// (#32 part 2 §2).
static ACTIVE_BOARD_PGID: Mutex<ActiveBoard> = Mutex::new(ActiveBoard {
    ended: false,
    pending: None,
    dispatch: None,
    squad: None,
});

/// Called by the `hook-wake` watchdog before it exits the process: both calls' groups.
pub fn kill_active_board_group() {
    let mut active = locked(&ACTIVE_BOARD_PGID);
    active.ended = true;
    for slot in [&active.pending, &active.dispatch, &active.squad]
        .into_iter()
        .flatten()
    {
        cancel_board(slot);
    }
}

/// How one `aib` call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardEnd {
    /// The exit code; a death by signal reads as `128 + signal`.
    Exited(i32),
    TimedOut,
    /// It could not be started: no `aib` on `PATH`.
    NoAib,
    /// The slot was cancelled: the caller is leaving.
    Cancelled,
}

/// What one `aib` call left behind.
#[derive(Clone, Debug)]
pub struct BoardRun {
    pub end: BoardEnd,
    pub stdout: Vec<u8>,
    /// More than [`BOARD_OUTPUT_CAP`] bytes came.
    pub overflowed: bool,
}

impl BoardRun {
    fn without_output(end: BoardEnd) -> BoardRun {
        BoardRun {
            end,
            stdout: Vec::new(),
            overflowed: false,
        }
    }
}

/// The board call (#32 §3): `aib pending --all-boards --to <names,comma> --reader
/// <first> --json` -- never a verb that marks mail read, accepts, or writes. With no
/// names (the identity-less pure seam) it keeps the pre-#32 `--to-me` shape.
fn aib_command(names: &[String]) -> Command {
    let mut command = Command::new("aib");
    match names.first() {
        Some(reader) => {
            command.args([
                "pending",
                "--all-boards",
                "--to",
                &names.join(","),
                "--reader",
                reader,
                "--json",
            ]);
        }
        None => {
            command.args(["pending", "--all-boards", "--to-me", "--json"]);
        }
    }
    command
}

/// The dispatch call (#32 part 2 §1): `aib dispatch list --all-boards --to <names,comma>
/// --reader <first> --json` -- read-only; cort never runs `mark`, `accept`, `done` or
/// `cancel`, and never marks mail read. It runs beside `pending`, under the same
/// bound with the same names (§2), so it is built from the same resolved identity and
/// never a verb that writes.
fn aib_dispatch_command(names: &[String]) -> Command {
    let reader = names.first().cloned().unwrap_or_default();
    let mut command = Command::new("aib");
    command.args([
        "dispatch",
        "list",
        "--all-boards",
        "--to",
        &names.join(","),
        "--reader",
        &reader,
        "--json",
    ]);
    command
}

/// Run one board command in its own process group under `bound`, registering it in `slot`.
/// The whole group is killed on the bound, and again when the leader exits: `aib` is a
/// wrapper, and nothing it started may outlive the call or hold the pipe.
pub fn run_board(mut command: Command, slot: &Mutex<BoardSlot>, bound: Duration) -> BoardRun {
    run_board_until(&mut command, slot, Instant::now() + bound)
}

fn run_board_until(command: &mut Command, slot: &Mutex<BoardSlot>, deadline: Instant) -> BoardRun {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = {
        let mut held = locked(slot);
        if held.cancelled {
            return BoardRun::without_output(BoardEnd::Cancelled);
        }
        if Instant::now() >= deadline {
            return BoardRun::without_output(BoardEnd::TimedOut);
        }
        let Ok(child) = command.spawn() else {
            return BoardRun::without_output(BoardEnd::NoAib);
        };
        held.pgid = Some(child.id() as i32);
        child
    };
    // Test seam: a stalled board thread, past its own bound with the child alive and the slot
    // lock free. Only then is the watchdog the one that has to kill the group.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CORT_TEST_BOARD_HOLD_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let pipe = child.stdout.take();
    let kept = Arc::new(Mutex::new((Vec::<u8>::new(), false)));
    let shared = Arc::clone(&kept);
    let (sent, got) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        if let Some(mut pipe) = pipe {
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut out = locked(&shared);
                        let room = BOARD_OUTPUT_CAP - out.0.len();
                        out.0.extend_from_slice(&buf[..n.min(room)]);
                        out.1 |= n > room;
                    }
                }
            }
        }
        let _ = sent.send(());
    });
    let end = loop {
        {
            // The reap and the clearing of `pgid` are one step under the lock.
            let mut held = locked(slot);
            match board_exited(&mut child) {
                Ok(true) => {
                    if held.pgid.take().is_some() {
                        crate::probe::kill_group(child.id());
                    }
                    let status = child.wait();
                    break if held.cancelled {
                        BoardEnd::Cancelled
                    } else {
                        status.map_or(BoardEnd::TimedOut, |status| {
                            BoardEnd::Exited(exit_code(status))
                        })
                    };
                }
                Ok(false) if Instant::now() < deadline => {}
                _ => {
                    if held.pgid.take().is_some() {
                        crate::probe::kill_group(child.id());
                    }
                    drop(held);
                    let reap_by = Instant::now() + BOARD_END_GRACE;
                    while Instant::now() < reap_by && !matches!(child.try_wait(), Ok(Some(_))) {
                        std::thread::sleep(BOARD_POLL);
                    }
                    break BoardEnd::TimedOut;
                }
            }
        }
        std::thread::sleep(BOARD_POLL);
    };
    let _ = got.recv_timeout(BOARD_END_GRACE);
    let (stdout, overflowed) = std::mem::take(&mut *locked(&kept));
    BoardRun {
        end,
        stdout,
        overflowed,
    }
}

/// Detect exit without reaping: the leader pins its pid until the group has been swept.
/// Holding the slot lock across this check, kill and wait also excludes a late canceller.
#[cfg(unix)]
fn board_exited(child: &mut std::process::Child) -> std::io::Result<bool> {
    // SAFETY: zero is a valid initial siginfo_t; waitid writes it through a live pointer.
    // WNOWAIT keeps this process's child waitable, preventing reuse of its pid/group id.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == -1
        {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(info.si_pid() != 0)
        }
    }
}

#[cfg(not(unix))]
fn board_exited(child: &mut std::process::Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(-1)
}

/// What the board thread sends back: a conflict (no call was made), or the finished run
/// with the identity it ran under.
enum BoardAnswer {
    /// A resolved view with no call behind it: an identity conflict, or no usable name.
    Settled(Box<BoardView>),
    Ran(BoardRun, Vec<String>, &'static str),
}

/// What the dispatch thread sends back (#32 part 2 §2): the finished run with the names
/// it ran under -- the same names as `pending`, one identity -- or no call at all (a
/// conflict or no usable name; the board answer says which).
enum DispatchAnswer {
    None,
    Ran(BoardRun, Vec<String>),
}

/// The live board calls: both `aib pending` and `aib dispatch list`, started beside the
/// transcript scan, joined before rendering. It is also the guard: dropping it, on any
/// path, cancels both calls and kills both groups (#32 part 2 §2).
pub(crate) struct BoardCall {
    slots: [Arc<Mutex<BoardSlot>>; 3],
    started: Instant,
    bound: Duration,
    rx_board: mpsc::Receiver<BoardAnswer>,
    rx_dispatch: mpsc::Receiver<DispatchAnswer>,
    rx_squad: mpsc::Receiver<SquadAnswer>,
}

impl BoardCall {
    /// Resolve once at the calls' start. `None` is a manual call with a fixed upper cap.
    /// The identity is resolved once, inside the two calls' shared budget (the tmux
    /// lookup costs up to 500 ms); a conflict or a host name too broken to use sends
    /// its view without spawning `aib` (#32 §2, §3). With names resolved, both children
    /// run at the same time under the same absolute deadline -- the dispatch call never
    /// extends the brief's budget (#32 part 2 §2).
    pub(crate) fn start(wake_deadline: Option<Instant>, project_id: Option<String>) -> BoardCall {
        let started = Instant::now();
        let time_left = wake_deadline.map_or(BOARD_MANUAL_CAP + BOARD_FINISH_RESERVE, |deadline| {
            deadline.saturating_duration_since(started)
        });
        let configured = std::env::var("CORT_ZONEIN_BOARD_TIMEOUT_MS").ok();
        let bound = board_timeout(configured.as_deref(), time_left);
        let slot_board = Arc::new(Mutex::new(BoardSlot::default()));
        let slot_dispatch = Arc::new(Mutex::new(BoardSlot::default()));
        let slot_squad = Arc::new(Mutex::new(BoardSlot::default()));
        {
            let mut active = locked(&ACTIVE_BOARD_PGID);
            let ended = active.ended;
            locked(&slot_board).cancelled = ended;
            locked(&slot_dispatch).cancelled = ended;
            locked(&slot_squad).cancelled = ended;
            active.pending = Some(Arc::clone(&slot_board));
            active.dispatch = Some(Arc::clone(&slot_dispatch));
            active.squad = Some(Arc::clone(&slot_squad));
        }
        let (tx_board, rx_board) = mpsc::channel();
        let (tx_dispatch, rx_dispatch) = mpsc::channel();
        let (tx_squad, rx_squad) = mpsc::channel();
        if let Some(bound) = bound {
            let theirs_board = Arc::clone(&slot_board);
            let theirs_dispatch = Arc::clone(&slot_dispatch);
            let theirs_squad = Arc::clone(&slot_squad);
            std::thread::spawn(move || {
                let inputs = crate::board_identity::live_inputs(project_id.as_deref());
                // #38: the squad call needs only the tmux session, so it starts before the
                // board identity is settled and never waits on it.
                let squad_session = inputs
                    .tmux_target
                    .as_deref()
                    .and_then(|target| target.split(':').next())
                    .filter(|session| !session.is_empty())
                    .map(str::to_string);
                match squad_session {
                    Some(session) => {
                        let deadline = started + bound;
                        std::thread::spawn(move || {
                            let run = run_board_until(
                                &mut squad_command(&session),
                                &theirs_squad,
                                deadline,
                            );
                            let _ = tx_squad.send(SquadAnswer::Ran(run));
                        });
                    }
                    None => {
                        let _ = tx_squad.send(SquadAnswer::NoSession);
                    }
                }
                match crate::board_identity::resolve(&inputs) {
                    crate::board_identity::Identity::Conflict(candidates) => {
                        let _ = tx_dispatch.send(DispatchAnswer::None);
                        let _ = tx_board.send(BoardAnswer::Settled(Box::new(BoardView {
                            outcome: "conflict",
                            conflict: candidates,
                            ..BoardView::skipped()
                        })));
                    }
                    crate::board_identity::Identity::NoName => {
                        let _ = tx_dispatch.send(DispatchAnswer::None);
                        let _ = tx_board.send(BoardAnswer::Settled(Box::new(BoardView {
                            outcome: "no_name",
                            ..BoardView::skipped()
                        })));
                    }
                    crate::board_identity::Identity::Names { names, basis } => {
                        let deadline = started + bound;
                        let board_names = names.clone();
                        let tx_board_child = tx_board.clone();
                        std::thread::spawn(move || {
                            let run = run_board_until(
                                &mut aib_command(&board_names),
                                &theirs_board,
                                deadline,
                            );
                            let _ = tx_board_child.send(BoardAnswer::Ran(run, board_names, basis));
                        });
                        let tx_dispatch_child = tx_dispatch.clone();
                        std::thread::spawn(move || {
                            let run = run_board_until(
                                &mut aib_dispatch_command(&names),
                                &theirs_dispatch,
                                deadline,
                            );
                            let _ = tx_dispatch_child.send(DispatchAnswer::Ran(run, names));
                        });
                    }
                }
            });
        } else {
            let _ = tx_board.send(BoardAnswer::Ran(
                BoardRun::without_output(BoardEnd::TimedOut),
                Vec::new(),
                "",
            ));
            let _ = tx_dispatch.send(DispatchAnswer::Ran(
                BoardRun::without_output(BoardEnd::TimedOut),
                Vec::new(),
            ));
            let _ = tx_squad.send(SquadAnswer::Ran(BoardRun::without_output(
                BoardEnd::TimedOut,
            )));
        }
        BoardCall {
            slots: [slot_board, slot_dispatch, slot_squad],
            started,
            bound: bound.unwrap_or_default(),
            rx_board,
            rx_dispatch,
            rx_squad,
        }
    }

    /// The board's answer with the dispatch's riding inside it (#32 part 2: one
    /// identity, one section), `new` marks judged against `stamp_ns`. Both receivers
    /// wait the same absolute deadline, so the second wait never extends the first.
    /// A receiver that times out cancels both calls' groups (#32 part 2 §2: nothing
    /// outlives the run) but never discards the answer the other side already
    /// delivered -- only the timed-out side reads as its own `timeout` view.
    pub(crate) fn join(&self, stamp_ns: Option<i64>) -> BoardView {
        let deadline = self.started + self.bound + BOARD_JOIN_GRACE;
        let board = match self
            .rx_board
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(answer) => answer,
            Err(_) => {
                self.cancel_both();
                BoardAnswer::Ran(BoardRun::without_output(BoardEnd::TimedOut), Vec::new(), "")
            }
        };
        let dispatch = match self
            .rx_dispatch
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(answer) => answer,
            Err(_) => {
                self.cancel_both();
                DispatchAnswer::Ran(BoardRun::without_output(BoardEnd::TimedOut), Vec::new())
            }
        };
        let mut board = match board {
            BoardAnswer::Settled(view) => *view,
            BoardAnswer::Ran(run, names, basis) => board_view(&run, stamp_ns, &names, basis),
        };
        if let DispatchAnswer::Ran(run, names) = dispatch {
            board.dispatch = dispatch_view(&run, &names);
        }
        // The squad answer waits the same deadline; a late one is its own `timeout`, never
        // a reason to drop the board's lines (#38).
        board.squad = match self
            .rx_squad
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(SquadAnswer::Ran(run)) => squad_view(&run),
            Ok(SquadAnswer::NoSession) => SquadView::unreadable("no tmux session"),
            Err(_) => {
                self.cancel_both();
                SquadView::unreadable("timeout")
            }
        };
        board
    }

    /// Stop both board calls: no spawn from now on, and the running groups, if any,
    /// are killed -- what the join's timeout path and the guard's drop both do.
    fn cancel_both(&self) {
        cancel_board(&self.slots[0]);
        cancel_board(&self.slots[1]);
        cancel_board(&self.slots[2]);
    }
}

impl Drop for BoardCall {
    fn drop(&mut self) {
        cancel_board(&self.slots[0]);
        cancel_board(&self.slots[1]);
        cancel_board(&self.slots[2]);
    }
}

/// The names a leading `To:` header carries, lowercased for matching (a BOM is stripped,
/// stacked `To:` lines all count, case-insensitive); empty when the body opens with no
/// `To:` header.
fn to_names(body: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut first = true;
    for line in body
        .strip_prefix('\u{feff}')
        .unwrap_or(body)
        .lines()
        .map(str::trim)
    {
        if line.is_empty() {
            continue;
        }
        let first_line = std::mem::replace(&mut first, false);
        let Some(rest) = line
            .get(..3)
            .filter(|head| head.eq_ignore_ascii_case("to:"))
            .and_then(|_| line.get(3..))
        else {
            // One bare `Re #N` line (a reply) may open the body, before the headers;
            // anything else ends them.
            let bare_re = first_line
                && line
                    .strip_prefix("Re #")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !bare_re {
                break;
            }
            continue;
        };
        names.extend(
            rest.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| name.to_ascii_lowercase()),
        );
    }
    names
}

/// One finished call as the renderer's input (§4.2, §12.8, #32 §4) under the identity it
/// ran as: to-you and broadcast marks from each body's leading `To:` header, the
/// to-you-first ordering, and the incomplete mark from a null receipt or `truncated`.
pub fn board_view(
    run: &BoardRun,
    stamp_ns: Option<i64>,
    names: &[String],
    basis: &str,
) -> BoardView {
    let unavailable = |outcome: &'static str, reason: Option<String>| BoardView {
        outcome,
        reason,
        names: names.to_vec(),
        basis: basis_or_empty(basis),
        ..BoardView::skipped()
    };
    let code = match run.end {
        // A cancelled call started and its answer was cut off (the join deadline
        // passed and cancelled the slot, #32 part 2 §2): it is a started call without
        // an answer, its own unavailable line -- never `skipped`, which reads as no
        // call. No-call cases travel as `BoardAnswer::Settled`, never as runs.
        BoardEnd::Cancelled => return unavailable("timeout", None),
        BoardEnd::NoAib => return unavailable("no_aib", None),
        BoardEnd::TimedOut => return unavailable("timeout", None),
        BoardEnd::Exited(2) => return unavailable("exit_2", None),
        BoardEnd::Exited(code @ (0 | 3)) => code,
        BoardEnd::Exited(code) => {
            return unavailable("exit_other", Some(format!("exit {code}")));
        }
    };
    let outcome = if code == 0 { "ok" } else { "exit_3" };
    if run.overflowed {
        return unavailable("bad_json", None);
    }
    // Exit 3 with nothing printed is every board failing, never bad json.
    if code == 3 && run.stdout.iter().all(u8::is_ascii_whitespace) {
        let mut view = unavailable(outcome, None);
        view.plus = true;
        return view;
    }
    let Some((read, plus)) = read_pending(&run.stdout) else {
        return unavailable("bad_json", None);
    };
    // Every exit 3 is an incomplete read (#32 review): some board failed, so whatever
    // came back cannot bound the pending set.
    let plus = plus || code == 3;
    let ours: Vec<String> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    let mut messages: Vec<BoardMessage> = read
        .into_iter()
        .map(|(created_ms, to, mut message)| {
            message.created_ms = created_ms;
            message.to_you = to.iter().any(|name| ours.contains(name));
            message.broadcast = to.iter().any(|name| name == "all" || name == "*");
            message.is_new = stamp_ns
                .is_some_and(|stamp| i128::from(created_ms) * 1_000_000 > i128::from(stamp));
            message
        })
        .collect();
    // To-you mail first, then broadcasts, newest first in each group (ids are per board,
    // so only the time orders messages across boards).
    messages.sort_by_key(|message| {
        let group = match (message.to_you, message.broadcast) {
            (true, _) => 0,
            (false, true) => 1,
            (false, false) => 2,
        };
        (group, std::cmp::Reverse(message.created_ms))
    });
    let to_you = messages.iter().filter(|message| message.to_you).count();
    BoardView {
        outcome,
        reason: None,
        names: names.to_vec(),
        basis: basis_or_empty(basis),
        pending: messages.len(),
        new: messages.iter().filter(|message| message.is_new).count(),
        to_you,
        plus,
        messages,
        conflict: Vec::new(),
        already: 0,
        // The pending call's view carries no dispatch part; the live caller ([`
        // BoardCall::join`], #32 part 2 §2) assigns the dispatch call's beside it.
        dispatch: DispatchView::skipped(),
        squad: SquadView::skipped(),
    }
}

/// A basis only a real resolution can supply; the empty seam stays empty.
fn basis_or_empty(basis: &str) -> &'static str {
    match basis {
        crate::board_identity::BASIS_AIB_NAME => crate::board_identity::BASIS_AIB_NAME,
        crate::board_identity::BASIS_CLAUDECAT => crate::board_identity::BASIS_CLAUDECAT,
        crate::board_identity::BASIS_CLAUDECAT_UNCHECKED => {
            crate::board_identity::BASIS_CLAUDECAT_UNCHECKED
        }
        crate::board_identity::BASIS_TMUX => crate::board_identity::BASIS_TMUX,
        crate::board_identity::BASIS_HOST => crate::board_identity::BASIS_HOST,
        _ => "",
    }
}

/// One message as `read_pending` hands it to `board_view`: its `created_at`
/// (milliseconds), its leading `To:` names, and the printed form so far.
type ReadMessage = (i64, Vec<String>, BoardMessage);

/// The live `aib pending --all-boards --json` shape (read 2026-12-17):
/// `{"name":..,"reader":..,"to":[..],"truncated":bool,"failed":[..],"boards":[{board,
/// receipt,no_receipt,truncated,pending:[{id,author,body,created_at}]}]}` as messages
/// with their `created_at` (milliseconds) and their leading `To:` names, deduplicated by
/// `(board, id)`, and whether the read was incomplete: a root `truncated: true`, any
/// unreadable board under `failed`, a board's null `receipt`, its `no_receipt: true` or
/// its own `truncated: true`. `None` is not that shape.
fn read_pending(stdout: &[u8]) -> Option<(Vec<ReadMessage>, bool)> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let mut seen = BTreeSet::new();
    let mut messages = Vec::new();
    let mut plus = value.get("truncated") == Some(&Value::Bool(true));
    plus |= value
        .get("failed")
        .is_some_and(|failed| failed.as_array().is_some_and(|f| !f.is_empty()));
    for entry in value.get("boards")?.as_array()? {
        let board = entry.get("board")?.as_str()?;
        plus |= entry.get("receipt").is_some_and(Value::is_null);
        plus |= entry.get("no_receipt") == Some(&Value::Bool(true));
        plus |= entry.get("truncated") == Some(&Value::Bool(true));
        for message in entry.get("pending")?.as_array()? {
            let id = message.get("id")?.as_i64()?;
            let created_ms = message.get("created_at")?.as_i64()?;
            if !seen.insert((board.to_string(), id)) {
                continue;
            }
            let author = message.get("author")?.as_str()?;
            let body = message.get("body")?.as_str()?;
            messages.push((
                created_ms,
                to_names(body),
                BoardMessage {
                    board: board.to_string(),
                    id: id.to_string(),
                    author: author.to_string(),
                    title: board_title(body),
                    is_new: false,
                    ..BoardMessage::default()
                },
            ));
        }
    }
    Some((messages, plus))
}

/// At most this many dispatch lines (#32 part 2 §3).
const MAX_DISPATCH_LINES: usize = 5;

/// One dispatch row as `read_dispatches` parsed it (#32 part 2 §1): every field a line
/// prints or counts by. A row missing a field its line needs (board, id, state) is
/// unreadable and never reaches this struct -- it marks the answer incomplete instead
/// -- and unknown extra fields are simply not read.
struct ParsedRow {
    board: String,
    id: String,
    state: String,
    assignee: Option<String>,
    accepted_at: Option<i64>,
    marked_at: Option<i64>,
    author: String,
    title: String,
}

/// The live `aib dispatch list --all-boards --json` shape (read from ccr-config#12,
/// #32 part 2 §1): `{"to":[..],"reader":"..","truncated":bool,"dispatches":[{board,id,
/// for,mode,to,state,author,title,created_at,read,no_receipt,marked_by,marked_at,
/// assignee,verified,accepted_at,done_at,evidence,cancelled_by,cancelled_at,
/// updated_at}]}` as rows, and whether the root said `truncated: true`. A row with a
/// missing or unknown field its line needs is dropped here and marks the answer
/// incomplete (`plus`, #32 part 2 §3); `None` is not that shape at all.
fn read_dispatches(stdout: &[u8]) -> Option<(Vec<ParsedRow>, bool)> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let mut rows = Vec::new();
    let mut unreadable = false;
    for entry in value.get("dispatches")?.as_array()? {
        // The fields a line needs: board, id, state (§3). Everything else the line
        // prints has a default, and unknown extra fields are not read.
        let (Some(board), Some(id), Some(state)) = (
            entry.get("board").and_then(Value::as_str),
            entry.get("id").and_then(Value::as_i64),
            entry.get("state").and_then(Value::as_str),
        ) else {
            unreadable = true;
            continue;
        };
        let field = |name: &str| entry.get(name);
        rows.push(ParsedRow {
            board: board.to_string(),
            id: id.to_string(),
            state: state.to_string(),
            assignee: field("assignee")
                .and_then(Value::as_str)
                .map(str::to_string),
            accepted_at: field("accepted_at").and_then(Value::as_i64),
            marked_at: field("marked_at").and_then(Value::as_i64),
            author: field("author")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: field("title")
                .and_then(Value::as_str)
                .unwrap_or("(no title)")
                .to_string(),
        });
    }
    let plus = value.get("truncated") == Some(&Value::Bool(true)) || unreadable;
    Some((rows, plus))
}

/// One `aib dispatch list` call's answer as the renderer's input (#32 part 2 §3): the
/// counts over **all** rows (never just the listed ones), the listed lines (at most
/// [`MAX_DISPATCH_LINES`]) -- a row is *yours* when it is `accepted` and its assignee
/// is one of our names (case-insensitive) or it is `open`; rows of one message for
/// several of our names (`each`) merge into one line when their states agree; accepted
/// by you first, then open, oldest `accepted_at`/`marked_at` first. The `dispatches`
/// call's outcome vocabulary is its own (`exit_4` is `board server too old`); only
/// exit 0 reads its body -- exit 3 is a failed call (§1), not a partial read, unlike
/// `pending`.
pub fn dispatch_view(run: &BoardRun, names: &[String]) -> DispatchView {
    let unavailable = |outcome: &'static str| DispatchView {
        outcome,
        ..DispatchView::skipped()
    };
    match run.end {
        // A cancelled call started and its answer was cut off at the join deadline
        // (#32 part 2 §2): its own `unknown (timeout)` line, never `skipped` -- a call
        // that ran must not look like no dispatches. No-call cases travel as
        // `DispatchAnswer::None`, never as runs.
        BoardEnd::Cancelled => return unavailable("timeout"),
        BoardEnd::NoAib => return unavailable("no_aib"),
        BoardEnd::TimedOut => return unavailable("timeout"),
        BoardEnd::Exited(0) => {}
        BoardEnd::Exited(2) => return unavailable("exit_2"),
        BoardEnd::Exited(3) => return unavailable("exit_3"),
        BoardEnd::Exited(4) => return unavailable("exit_4"),
        BoardEnd::Exited(_) => return unavailable("exit_other"),
    }
    if run.overflowed {
        return unavailable("bad_json");
    }
    let Some((rows, plus)) = read_dispatches(&run.stdout) else {
        return unavailable("bad_json");
    };
    // A row accepted by another name (or by no assignee) is counted, never listed.
    let ours: Vec<String> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    let mut accepted_by_you = 0;
    let mut open = 0;
    let mut by_others = 0;
    let mut plus = plus;
    // The listed candidates, in answer order, for merging and sorting below.
    struct Candidate<'a> {
        row: &'a ParsedRow,
        state: &'static str,
        assignee: Option<String>,
        at_ms: Option<i64>,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for row in &rows {
        match row.state.as_str() {
            "open" => {
                open += 1;
                candidates.push(Candidate {
                    row,
                    state: "open",
                    assignee: None,
                    at_ms: row.marked_at,
                });
            }
            "accepted"
                if row
                    .assignee
                    .as_deref()
                    .is_some_and(|assignee| ours.contains(&assignee.to_ascii_lowercase())) =>
            {
                accepted_by_you += 1;
                candidates.push(Candidate {
                    row,
                    state: "accepted",
                    assignee: row.assignee.clone(),
                    at_ms: row.accepted_at,
                });
            }
            "accepted" => by_others += 1,
            // Known finished states are not in the default list (§1) and are excluded
            // without marking the answer incomplete.
            "done" | "cancelled" => {}
            // An unknown state word is unreadable: incomplete, never a smaller total.
            _ => plus = true,
        }
    }
    let single_line = |candidate: &Candidate| DispatchLine {
        board: candidate.row.board.clone(),
        id: candidate.row.id.clone(),
        state: candidate.state,
        assignees: candidate.assignee.clone().into_iter().collect(),
        at_ms: candidate.at_ms,
        author: candidate.row.author.clone(),
        title: candidate.row.title.clone(),
        named_in_item: false,
    };
    // Rows of one message (same board and id) whose states agree are one line (§3): the
    // `each` case for several of our names. The merged line takes the oldest time, every
    // acceptor and the first row's author and title; disagreeing rows keep their own
    // lines, and rows taken by others never join (they are counted, never listed).
    let mut lines: Vec<DispatchLine> = Vec::new();
    let mut taken = vec![false; candidates.len()];
    for index in 0..candidates.len() {
        if taken[index] {
            continue;
        }
        taken[index] = true;
        let mut members = vec![index];
        for other in index + 1..candidates.len() {
            if !taken[other]
                && candidates[other].row.board == candidates[index].row.board
                && candidates[other].row.id == candidates[index].row.id
            {
                members.push(other);
            }
        }
        for &member in &members {
            taken[member] = true;
        }
        let agree = members
            .iter()
            .all(|&member| candidates[member].state == candidates[index].state);
        if !agree {
            lines.extend(
                members
                    .iter()
                    .map(|&member| single_line(&candidates[member])),
            );
            continue;
        }
        let at_ms = members
            .iter()
            .filter_map(|&member| candidates[member].at_ms)
            .min();
        let assignees = members
            .iter()
            .filter_map(|&member| candidates[member].assignee.clone())
            .collect();
        let first = &candidates[index];
        lines.push(DispatchLine {
            board: first.row.board.clone(),
            id: first.row.id.clone(),
            state: first.state,
            assignees,
            at_ms,
            author: first.row.author.clone(),
            title: first.row.title.clone(),
            named_in_item: false,
        });
    }
    // Accepted by you first, then open; oldest first in each (§3). Stable, so ties keep
    // the answer's order; a missing time is not known to be the oldest, so it sorts last.
    lines.sort_by_key(|line| (line.state != "accepted", line.at_ms.unwrap_or(i64::MAX)));
    lines.truncate(MAX_DISPATCH_LINES);
    DispatchView {
        outcome: "ok",
        accepted_by_you,
        open,
        by_others,
        plus,
        lines,
    }
}

/// `aib read --titles`' rule: the first line that is neither blank nor a `To:` header, a
/// bare `Re #N` line joined with the one after it, cut to [`TITLE_BYTES`].
fn board_title(body: &str) -> String {
    let mut lines = body
        .strip_prefix('\u{feff}')
        .unwrap_or(body)
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line
                    .get(..3)
                    .is_some_and(|head| head.eq_ignore_ascii_case("to:"))
        });
    let Some(first) = lines.next() else {
        return "(no title)".to_string();
    };
    let is_re = first
        .strip_prefix("Re #")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let mut title = match lines.next().filter(|_| is_re) {
        Some(next) => format!("{first} {next}"),
        None => first.to_string(),
    };
    let mut end = title.len().min(TITLE_BYTES);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    title.truncate(end);
    title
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
/// role unknown, and still exits 0 through its caller. The board runs on degraded paths
/// too, under the same identity; a headless run (`CORT_WAKE_CLAIM=0` or an `sdk-*`
/// entrypoint) reads no board on any path (#32 review).
pub fn run(input: &Input) -> Result<Outcome, String> {
    let session =
        crate::handoff::normalize_identity("session", input.session.as_deref().unwrap_or(""))?;
    // The environment is read once here, at the edge, like `cort wake` reads it.
    let headless = crate::afk_local::is_headless(
        std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
        std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
    );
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
        return Ok(degraded(session, &word, &input.root, headless));
    }
    let (url, token) = crate::memory_store::session_config()
        .ok()
        .flatten()
        .expect("config was Some above");
    let ledger = match crate::zoneout::ledger_for(&url, &token) {
        Ok(ledger) => ledger,
        Err(_) => return Ok(degraded(session, "failed", &input.root, headless)),
    };
    match crate::wake::run_cli_zonein_with(
        &ledger,
        &input.root,
        &session,
        Some(crate::data_dir::data_dir()),
        headless,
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
        Err(error) => Ok(degraded(
            session,
            crate::wake::failure_outcome(&error),
            &input.root,
            headless,
        )),
    }
}

/// The database-absent/failed rendering (§12.7): the local file alone, role unknown (so
/// neither `continuing (no role)` nor `snap: none` prints), the scan still run against the
/// stored transcript path when a stamp is present, then the one `roles:` line. The board
/// uses the same identity as everywhere else (#32 §3); the project id is resolved locally
/// from the root (`session_project_ids`) whenever that works, so the foreign-project
/// conflict still applies when only the database is missing. When the project truly is
/// unknown a matched row still names the reader, with the project-not-checked basis.
/// A headless run makes no call: `board: skipped`.
fn degraded(session: String, word: &str, root: &Path, headless: bool) -> Outcome {
    let project_id = crate::memory_store::session_project_ids(root)
        .ok()
        .map(|(project_id, _)| project_id);
    let call = (!headless).then(|| BoardCall::start(None, project_id));
    let board_of = |stamp: Option<i64>| match &call {
        Some(call) => call.join(stamp),
        None => BoardView::skipped(),
    };
    let base = crate::data_dir::data_dir();
    let local = crate::seed_store::read_seed(&base, &session).map(|(seed, _bytes)| seed);
    let roles_line = format!("roles: unavailable ({word})");
    match local {
        None => {
            let board = board_of(None);
            let mut lines = vec!["note: none".to_string(), no_seed_line(Some(&base))];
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
            let stamp = seed.zoned_out_at_ns;
            let mut board = board_of(stamp);
            // The verb lists every item (uncapped), so every item's text may name a
            // message the board must not repeat.
            let texts: Vec<String> = seed.items.iter().map(|item| item.text.clone()).collect();
            mark_already_listed(&mut board, &texts);
            // The dispatch rules ride the same displayed texts (#32 part 2 §3): a
            // message listed as a dispatch is not repeated as mail, and a row an item
            // names keeps its line without the title.
            if board.dispatch.outcome != "skipped" {
                mark_dispatch_listed(&mut board);
                mark_dispatch_named_in_items(&mut board.dispatch, &texts);
            }
            let (note_full, _) = render_note_section(
                seed.note.as_ref(),
                &session,
                Some("note: none written before this compact"),
            );
            // One classification pass serves the rendered lines and the counts alike.
            let stamped = stamp.is_some();
            let states: Option<Vec<ItemState>> = stamped.then(|| {
                seed.items
                    .iter()
                    .map(|item| classify(item, &scan.ends))
                    .collect()
            });
            let (seeded_full, _) = seeded_section_lines(&SeededRender {
                items: &seed.items,
                from_local: true,
                stamp_ns: stamp,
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

/// What the squad thread sends back (#38): the finished `claudecat fleet whoami` run, or no
/// call at all because this run is in no tmux session and so has no name to ask about.
enum SquadAnswer {
    NoSession,
    Ran(BoardRun),
}

/// The squad call (#38, claudecat #47): `claudecat fleet whoami --as ./<tmux session> --json`
/// -- read-only. Squads, captains, a host's coordinator and the steward are claudecat's to
/// decide; cort only shows what it answers and keeps no role meaning of its own.
fn squad_command(session: &str) -> Command {
    let mut command = Command::new("claudecat");
    command.args(["fleet", "whoami", "--as", &format!("./{session}"), "--json"]);
    command
}

/// One role holder as `fleet whoami` names it: a label (claudecat's words, such as
/// `隊長（監督指定）`) and where it sits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SquadHolder {
    pub label: Option<String>,
    pub host: Option<String>,
    pub session: Option<String>,
}

/// This session's squad as claudecat answered it (#38). `outcome`: `skipped` (no call),
/// `ok`, `unknown` (claudecat has no row for this session) or `unreadable` (`reason` says why).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquadView {
    pub outcome: &'static str,
    pub reason: Option<String>,
    pub squad: Option<String>,
    pub is_captain: bool,
    pub captain: Option<SquadHolder>,
    pub host_coordinator: Option<SquadHolder>,
    pub steward: Option<SquadHolder>,
}

impl SquadView {
    pub fn skipped() -> SquadView {
        SquadView {
            outcome: "skipped",
            reason: None,
            squad: None,
            is_captain: false,
            captain: None,
            host_coordinator: None,
            steward: None,
        }
    }

    pub fn unreadable(reason: &str) -> SquadView {
        SquadView {
            outcome: "unreadable",
            reason: Some(reason.to_string()),
            ..SquadView::skipped()
        }
    }
}

fn holder(value: Option<&Value>) -> Option<SquadHolder> {
    let text = |object: &Value, key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    match value? {
        Value::Object(_) => {
            let object = value?;
            let holder = SquadHolder {
                label: text(object, "label"),
                host: text(object, "host"),
                session: text(object, "session"),
            };
            (holder != SquadHolder::default()).then_some(holder)
        }
        Value::String(label) if !label.trim().is_empty() => Some(SquadHolder {
            label: Some(label.clone()),
            ..SquadHolder::default()
        }),
        _ => None,
    }
}

/// Read one finished `fleet whoami` run. Every failure is one `unreadable` view: the squad
/// line must never hold up or break the brief.
pub fn squad_view(run: &BoardRun) -> SquadView {
    let code = match run.end {
        BoardEnd::Exited(code) => code,
        BoardEnd::NoAib => return SquadView::unreadable("claudecat missing"),
        BoardEnd::TimedOut | BoardEnd::Cancelled => return SquadView::unreadable("timeout"),
    };
    // claudecat answers a session it has no row for with its full JSON and exit 1 (read
    // 2026-12-24 on i514400RTX4060Ti), so an answer that carries `known` is read whatever the
    // exit code; only a run with no such answer falls back to the code.
    let answer = (!run.overflowed)
        .then(|| serde_json::from_slice::<Value>(&run.stdout).ok())
        .flatten()
        .filter(|v| v.get("known").is_some_and(Value::is_boolean));
    let Some(answer) = answer else {
        return SquadView::unreadable(&if code == 0 {
            "bad answer".to_string()
        } else {
            format!("exit {code}")
        });
    };
    if answer.get("known").and_then(Value::as_bool) != Some(true) {
        return SquadView {
            outcome: "unknown",
            ..SquadView::skipped()
        };
    }
    SquadView {
        outcome: "ok",
        reason: None,
        squad: answer
            .get("squad")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string),
        is_captain: answer.get("is_captain").and_then(Value::as_bool) == Some(true),
        captain: holder(answer.get("captain")),
        host_coordinator: holder(answer.get("host_coordinator")),
        steward: holder(answer.get("steward")),
    }
}

fn holder_text(holder: &SquadHolder, default_label: &str) -> String {
    let place = match (&holder.host, &holder.session) {
        (Some(host), Some(session)) => format!(
            " {}/{}",
            crate::wake::clean(host),
            crate::wake::clean(session)
        ),
        (Some(host), None) => format!(" {}", crate::wake::clean(host)),
        (None, Some(session)) => format!(" {}", crate::wake::clean(session)),
        (None, None) => String::new(),
    };
    format!(
        "{}{place}",
        crate::wake::clean(holder.label.as_deref().unwrap_or(default_label))
    )
}

/// The squad line (#38): `squad: tools · 隊長（監督指定） NUC11i5/persona` (the captain's own
/// session adds ` (this session)`), then the host's coordinator and the steward when claudecat
/// names them. A session claudecat knows with no squad reads `squad: none`; one it has no row
/// for `squad: none (not registered in claudecat)`; any failure `squad: 讀不到 (<reason>)`,
/// never a missing line. No call, no line.
pub fn squad_line(view: &SquadView) -> Option<String> {
    match view.outcome {
        "skipped" => None,
        "unknown" => Some("squad: none (not registered in claudecat)".to_string()),
        "ok" => {
            let mut parts = vec![view
                .squad
                .as_deref()
                .map_or_else(|| "none".to_string(), crate::wake::clean)];
            if let Some(captain) = &view.captain {
                let mut text = holder_text(captain, "隊長");
                if view.is_captain {
                    text.push_str(" (this session)");
                }
                parts.push(text);
            }
            if let Some(coordinator) = &view.host_coordinator {
                parts.push(holder_text(coordinator, "同機協調員"));
            }
            if let Some(steward) = &view.steward {
                parts.push(holder_text(steward, "總管"));
            }
            Some(format!("squad: {}", parts.join(" · ")))
        }
        _ => Some(format!(
            "squad: 讀不到 ({})",
            crate::wake::clean(view.reason.as_deref().unwrap_or("unknown"))
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A squad answer already in: these tests are about the two board calls.
    fn no_squad() -> mpsc::Receiver<SquadAnswer> {
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(SquadAnswer::NoSession);
        rx
    }

    #[test]
    fn board_join_uses_the_calls_resolved_bound() {
        let (tx, rx_board) = mpsc::channel();
        let (tx_dispatch, rx_dispatch) = mpsc::channel();
        let call = BoardCall {
            slots: [
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
            ],
            started: Instant::now() - Duration::from_secs(6),
            bound: Duration::from_secs(7),
            rx_board,
            rx_dispatch,
            rx_squad: no_squad(),
        };
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = tx.send(BoardAnswer::Ran(
                BoardRun {
                    end: BoardEnd::Exited(0),
                    stdout: br#"{"boards":[]}"#.to_vec(),
                    overflowed: false,
                },
                vec!["reader".to_string()],
                crate::board_identity::BASIS_AIB_NAME,
            ));
            let _ = tx_dispatch.send(DispatchAnswer::Ran(
                BoardRun {
                    end: BoardEnd::Exited(0),
                    stdout: br#"{"truncated":false,"dispatches":[]}"#.to_vec(),
                    overflowed: false,
                },
                vec!["reader".to_string()],
            ));
        });
        let view = call.join(None);
        assert_eq!(view.outcome, "ok");
        assert_eq!(view.names, vec!["reader".to_string()]);
        // The dispatch answer rides inside the same view, with its own outcome (#32
        // part 2).
        assert_eq!(view.dispatch.outcome, "ok");
        sender.join().unwrap();
    }

    #[test]
    fn a_delivered_answer_survives_the_other_receiver_timing_out() {
        // #32 part 2 §2: one receiver timing out cancels both calls' groups, but an
        // answer the other already delivered stays -- only the missing side reads as
        // its own `timeout` view, and the received answer is never discarded.
        let (tx_board, rx_board) = mpsc::channel();
        let (_tx_dispatch, rx_dispatch) = mpsc::channel();
        let call = BoardCall {
            slots: [
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
            ],
            started: Instant::now() - Duration::from_secs(60),
            bound: Duration::from_millis(30),
            rx_board,
            rx_dispatch,
            rx_squad: no_squad(),
        };
        tx_board
            .send(BoardAnswer::Ran(
                BoardRun {
                    end: BoardEnd::Exited(0),
                    stdout: br#"{"boards":[]}"#.to_vec(),
                    overflowed: false,
                },
                vec!["reader".to_string()],
                crate::board_identity::BASIS_AIB_NAME,
            ))
            .unwrap();
        // The dispatch sender stays connected and silent, so its receiver really times out.
        let view = call.join(None);
        assert_eq!(view.outcome, "ok", "the delivered board answer survives");
        assert_eq!(view.names, vec!["reader".to_string()]);
        assert_eq!(
            view.dispatch.outcome, "timeout",
            "the missing side reads as its own timeout"
        );

        // The mirror: the board receiver times out, the delivered dispatch answer
        // survives.
        let (_tx_board, rx_board) = mpsc::channel();
        let (tx_dispatch, rx_dispatch) = mpsc::channel();
        let call = BoardCall {
            slots: [
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
                Arc::new(Mutex::new(BoardSlot::default())),
            ],
            started: Instant::now() - Duration::from_secs(60),
            bound: Duration::from_millis(30),
            rx_board,
            rx_dispatch,
            rx_squad: no_squad(),
        };
        tx_dispatch
            .send(DispatchAnswer::Ran(
                BoardRun {
                    end: BoardEnd::Exited(0),
                    stdout: br#"{"truncated":false,"dispatches":[]}"#.to_vec(),
                    overflowed: false,
                },
                vec!["reader".to_string()],
            ))
            .unwrap();
        let view = call.join(None);
        assert_eq!(
            view.outcome, "timeout",
            "the missing board side reads as its own timeout"
        );
        assert_eq!(
            view.dispatch.outcome, "ok",
            "the delivered dispatch answer survives"
        );
    }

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

#[cfg(test)]
mod squad_tests {
    use super::*;

    fn ran(code: i32, out: &str) -> BoardRun {
        BoardRun {
            end: BoardEnd::Exited(code),
            stdout: out.as_bytes().to_vec(),
            overflowed: false,
        }
    }

    fn line(run: &BoardRun) -> Option<String> {
        squad_line(&squad_view(run))
    }

    #[test]
    fn a_known_session_names_its_squad_and_each_holder_claudecat_gives() {
        let answer = r#"{"known":true,"squad":"tools","is_captain":true,
            "captain":{"label":"隊長（監督指定）","host":"NUC11i5","session":"persona"},
            "host_coordinator":{"label":"同機協調員","host":"NUC11i5","session":"bsrnuc"},
            "steward":"總管 cortred"}"#;
        assert_eq!(
            line(&ran(0, answer)).unwrap(),
            "squad: tools · 隊長（監督指定） NUC11i5/persona (this session) · 同機協調員 NUC11i5/bsrnuc · 總管 cortred"
        );
        assert_eq!(
            line(&ran(0, r#"{"known":true,"squad":null,"captain":null}"#)).unwrap(),
            "squad: none"
        );
        // A holder claudecat leaves unlabelled gets the role's own word.
        assert_eq!(
            line(&ran(
                0,
                r#"{"known":true,"squad":"bsr","captain":{"host":"gpu","session":"bsrgpu"}}"#
            ))
            .unwrap(),
            "squad: bsr · 隊長 gpu/bsrgpu"
        );
    }

    #[test]
    fn an_unknown_session_and_every_failure_are_one_line() {
        // claudecat exits 1 for a session it does not know, with its JSON on stdout.
        for code in [0, 1] {
            assert_eq!(
                line(&ran(code, r#"{"known":false,"squad":null}"#)).unwrap(),
                "squad: none (not registered in claudecat)"
            );
        }
        for (run, reason) in [
            (ran(2, ""), "exit 2"),
            (ran(0, "not json"), "bad answer"),
            (ran(0, "[]"), "bad answer"),
            (
                BoardRun::without_output(BoardEnd::NoAib),
                "claudecat missing",
            ),
            (BoardRun::without_output(BoardEnd::TimedOut), "timeout"),
            (BoardRun::without_output(BoardEnd::Cancelled), "timeout"),
        ] {
            assert_eq!(line(&run).unwrap(), format!("squad: 讀不到 ({reason})"));
        }
        let mut overflowed = ran(0, r#"{"known":true}"#);
        overflowed.overflowed = true;
        assert_eq!(line(&overflowed).unwrap(), "squad: 讀不到 (bad answer)");
        assert_eq!(squad_line(&SquadView::skipped()), None, "no call, no line");
    }

    #[test]
    fn the_squad_line_leads_every_board_form() {
        let mut board = BoardView {
            outcome: "no_name",
            ..BoardView::skipped()
        };
        board.squad = SquadView::unreadable("no tmux session");
        assert_eq!(
            board_lines(&board, false),
            vec![
                "squad: 讀不到 (no tmux session)".to_string(),
                "board: not read, no usable board name; set AIB_NAME".to_string(),
            ]
        );
    }
}
