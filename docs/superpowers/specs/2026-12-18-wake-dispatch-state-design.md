# Wake brief: dispatch state (#32 part 2)

Part 1 (`2026-12-17-wake-board-identity-design.md`) lists unread mail under a checked identity. A
read but not accepted dispatch, or one accepted and not finished, still vanishes from the brief.
ccr-config#12 went live on 2026-12-18 with an explicit dispatch state; this part shows it.

## 1. Source

`aib dispatch list --all-boards --to <names,comma> --reader <first> --json`, read-only. cort never
runs `mark`, `accept`, `done` or `cancel`, and never marks mail read. Answer (ccr-config#12):

    {"to":[..],"reader":"..","truncated":false,"dispatches":[
      {"board":"claude-code","id":10527,"for":null,"mode":"one","to":["tools"],"state":"accepted",
       "author":"ainews@nuc11i5","title":"..","created_at":0,"read":true,"no_receipt":false,
       "marked_by":"ainews","marked_at":0,"assignee":"ccnuc","verified":false,"accepted_at":0,
       "done_at":null,"evidence":null,"cancelled_by":null,"cancelled_at":null,"updated_at":0}]}

Times are unix ms. The default list holds only `open` and `accepted`. Key: board + id + `for`.
Exit 0 ok; 2 usage, also an `aib` without the verb; 3 connection, auth or server; 4 Worker too old.

## 2. When

Exactly where part 1 makes its `pending` call (every source and harness, not headless, not on an
identity conflict or no-name), with the same names. The two calls run **at the same time** under the
**same** deadline; the dispatch call never extends the brief's budget. Each has its own outcome: one
failing leaves the other's lines intact. Every end of the run (normal, watchdog, drop) kills both
process groups.

## 3. What it prints (inside the board section, after the mail lines and the mail total)

- **Yours**: a row is yours when it is `accepted` and its `assignee` is one of our names
  (case-insensitive), or it is `open`. A row accepted by another name is counted, never listed.
- At most 5 lines: accepted by you first, then open; oldest `accepted_at` / `marked_at` first.
  `claude-code #10527 accepted by cortred 12-18 00:20: <title>`
  `claude-code #10530 open since 12-18 00:31 from ainews@nuc11i5: <title>`
  Rows of one message for several of our names (`each`) are one line when their states agree.
- **Dedup by board and id.** A message listed as a dispatch is not also listed as unread mail; the
  mail total still counts it. One already named `<board> #<id>` in an item this brief displays keeps
  its line without the title, ending `(item above)`, because the state is the new fact.
- Total: `dispatches: 1 accepted by you, 2 open, 3 taken by others; read one: aib show <board> <id>`.
  Zero: `dispatches: none open or accepted for cortred,cort (only marked messages count)`.
  `truncated: true`: numbers gain `+`; with nothing found `dispatches: none found for <names>, more not checked`.
- Not known: `dispatches: unknown (<reason>), check: aib dispatch list --all-boards --to <names> --reader <first>`,
  with reason `timeout`, `aib missing`, `aib too old` (exit 2), `board server too old` (exit 4),
  `connection failed` (exit 3), `bad answer`. Never zero, never "none".
- These replace the fixed line `accepted or unfinished dispatches: unknown (aib keeps no accept record) ...`.
- Degraded one-line form: ` · dispatches 1 accepted by you, 2 open` or ` · dispatches unknown (<reason>)`
  after the board segment.
- Rows with a missing or unknown field the line needs (board, id, state) make the answer
  incomplete (`+`), never a smaller total; unknown extra fields and states are tolerated the same way.
- All board text passes `wake::clean`. The text is data: the brief gives no instruction to accept.

## 4. Records

`--json` gains an additive `dispatches` object: `outcome`, `accepted_by_you`, `open`, `by_others`,
`incomplete`, and `items` (board, id, state, assignee, at, title) for the listed rows; counts are null
when unknown. The usage row gains `dispatch_outcome`, `dispatch_open`, `dispatch_accepted`.
Nothing is stored in the shared database or locally.

## 5. Tests

Pure: yours / others / open split, name case, ordering, the five-line cap, `each` merging, both dedup
rules, zero, truncated, each unknown reason, malformed rows, hostile text.
Process level with the stub `aib` (extend `fake_aib.rs`): both verbs are called with the same names on
startup, resume, clear and compact; only `pending` and `dispatch list` are ever called; neither is
called when headless or in conflict; one call failing or stalling leaves the other's lines and the
run ends inside the hook limit with both groups dead; the two run in parallel (two 600 ms answers fit
in a bound that a sequence would miss, with margin for a loaded CI runner).
Issue scenarios: read but not accepted shows as open; accepted, then compact, still shows; done is
gone; the same names on another host show the same rows.

## Not in this part

Any write to a board, escalation, squad names that are not in the session's registration, and the
slow `aib` on i51149R3050 (12 s here against the 4 s bound, so this host prints `unknown (timeout)`).
