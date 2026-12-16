//! Does the product's cloud search give the whole-ledger recall's answer on real queries?
//!
//! Replays every real `cort memory recall "<query>"` found in Claude Code transcripts (the walk
//! and the query extraction are `recall_hits`'s) twice through the product itself: once with
//! `select_whole_with`, today's selection over every row of the ledger (the baseline), and once
//! with `select_search_with`, the search `cort memory recall` ships, which returns only the rows
//! its query can match (a query past the term cap goes through the whole read, as recall answers
//! it). Only a call's positional query is replayed, never its `--also` values; a `--keys` call is
//! skipped and counted. The eval owns no SQL: it grades the statements that ship, not a copy of them.
//! It compares the selection (ids in order and the partial flag), not the rendered recall output.
//! Hidden entries are left out on both sides, as a plain `recall` leaves them out. Both reads
//! create any of the five memory tables that are missing (`CREATE TABLE IF NOT EXISTS`) and write
//! nothing else. Since 2c A4 (2026-12-15) both selectors are the scored variants when the report
//! threads one `project_strength_and_stale` pair per scope into both sides alike, so the replay
//! grades the strength ordering shipped recall applies (§4.2) and, since 2026-12-16, its
//! long-quiet-expired demotion; the pair's own read is the
//! harness's, outside the selectors' trips/rows accounting.
//!
//! The same replay runs a second time bound to `GLOBAL_PROJECT` (#20 t6): explicit recall merges
//! global lessons through a second search trip over that pseudo-project, so the report carries
//! `global` groups graded exactly as the project groups are (search-with-globals equal to
//! whole-with-globals, hidden — archived or wrong-marked — globals excluded on both sides, trips
//! ≤2 per scope). The product's 5-per-query cap and omission count are graded at the product level
//! (#20 a5): uncapped selector equality here implies capped equality downstream. When the global
//! ledger holds no rows the report gains no `global` key at all, byte-identical to the pre-#20
//! baseline, and statement kinds name only on the error path, as they always have.
//!
//! The fixture also seeds the project scope's 2c groups (t7): a wrong-marked entry with a
//! partial sibling, an archived-then-restored entry, and a malformed `wrong` row the fold
//! cannot decode — search equals whole-ledger selection through all three (§6.2, a5/a16),
//! the wrong exclusion in one trip and the malformed disagreement in at most two.
//!
//! 2b t6 (§4.4, a20): the transcript replay itself is tag-free and byte-identical to the
//! 114/114 baseline — both selectors are called with `&[]` tags there. The seeded tag/tree
//! groups live in the unit fixture below (a throwaway in-memory ledger, never the real one):
//! tag-filtered selections (AND, derived `machine`/`source` incl. the unsourced exclusion,
//! frozen hidden tags, wrong+tag) and tree selections (the a12 two-step chain, the a13
//! gated-stage-2 resend, the canonical-disagreement resend) are graded whole-vs-search on
//! ids, the partial flag and the shipped `parent`/`children`/`path` decoration, with trips
//! ≤2 per scope and `server_rows_read` reported (the tree statement's cost stays visible,
//! §4.4) — and no statement-kind field joins the report on the success path.

use crate::recall_hits::{queries, Found};
use cort::memory_store::{
    project_strength_and_stale, select_search_scored_stale_with, select_whole_scored_stale_with,
    Ledger,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Instant;

/// `cjk` (any non-ASCII char), else `identifier` (a term with `- _ . / :` or letters mixed with
/// digits), else `english`.
pub fn group_of(query: &str) -> &'static str {
    if !query.is_ascii() {
        return "cjk";
    }
    let identifier = query.split_whitespace().any(|t| {
        t.contains(['-', '_', '.', '/', ':'])
            || (t.chars().any(|c| c.is_ascii_alphabetic()) && t.chars().any(|c| c.is_ascii_digit()))
    });
    if identifier {
        "identifier"
    } else {
        "english"
    }
}

#[derive(Default)]
struct Group {
    queries: u64,
    equal: u64,
    baseline_hits: u64,
    partial: u64,
    rows: Vec<u64>,
    trips: Vec<u64>,
    ms: Vec<u64>,
    baseline_ms: Vec<u64>,
    server_rows_read: Vec<Option<u64>>,
    baseline_server_rows_read: Vec<Option<u64>>,
}

/// One group's figures, the shape both scopes' groups carry.
fn group_value(g: &Group) -> Value {
    json!({
        "queries": g.queries,
        "equal": g.equal,
        "baseline_hits": g.baseline_hits,
        "partial": g.partial,
        "rows": sum_max(&g.rows),
        "trips": sum_max(&g.trips),
        "ms": p50_max(&g.ms),
        "baseline_ms": p50_max(&g.baseline_ms),
        "server_rows_read": known_sum_max(&g.server_rows_read),
        "baseline_server_rows_read": known_sum_max(&g.baseline_server_rows_read),
    })
}

fn sum_max(v: &[u64]) -> Value {
    json!({"sum": v.iter().sum::<u64>(), "max": v.iter().max().copied().unwrap_or(0)})
}

/// `sum_max`, or `null` when any value is unknown: a sum missing a term would understate.
fn known_sum_max(v: &[Option<u64>]) -> Value {
    v.iter()
        .copied()
        .collect::<Option<Vec<u64>>>()
        .map_or(Value::Null, |known| sum_max(&known))
}

fn p50_max(v: &[u64]) -> Value {
    let mut s = v.to_vec();
    s.sort_unstable();
    json!({"p50": s.get(s.len() / 2).copied().unwrap_or(0), "max": s.last().copied().unwrap_or(0)})
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Replay `queries` against memory project `project` (its alias component is the product's to
/// resolve) and, per query, against `GLOBAL_PROJECT` the same way, and build the report. Each
/// occurrence counts; both sides fold the lifecycle at
/// `now_ns`, so a state boundary cannot fall between them. A query either side fails on stops the
/// report, naming its place, its side and how many were equal before it: an integrity error fails
/// every query alike, and a figure computed past an outage would not describe the ledger. No
/// queries, or a baseline that is empty for every query (a wrong project id reads an empty
/// ledger), is an error rather than a vacuous pass. `skipped_keys` is reported as given: the `--keys`
/// calls the transcript walk left out. A statement the server refused in the replay is named
/// with its trip, step, kind, query and the server's message.
pub fn report(
    ledger: &Ledger,
    project: &str,
    queries: &[String],
    skipped_keys: u64,
    now_ns: i128,
) -> Result<Value, String> {
    if queries.is_empty() {
        return Err("no recall queries to replay".into());
    }
    let n = queries.len();
    let global = cort::memory_store::global_project();
    // Explicit-recall strength ordering (2c §4.2 as amended 2026-12-15): one score map per
    // scope, read once through the shipped bounded read, threaded identically into both
    // selectors — the replay grades the ordering shipped recall applies, with no eval-side
    // copy of the sort. A failed read degrades to all-zero scores on both sides alike.
    // Visibility degrade (2026-12-16): the same one read per scope also names its
    // long-quiet-expired ids, threaded identically — the replay grades the demotion
    // shipped recall applies, and a failed read degrades to no demotion on both sides.
    let (project_scores, project_stale) = project_strength_and_stale(ledger, project, now_ns);
    let (global_scores, global_stale) = project_strength_and_stale(ledger, global, now_ns);
    let mut groups: BTreeMap<&'static str, Group> = BTreeMap::new();
    let mut mismatches = Vec::new();
    let mut equal = 0u64;
    let mut global_groups: BTreeMap<&'static str, Group> = BTreeMap::new();
    let mut global_mismatches = Vec::new();
    let mut global_equal = 0u64;
    // The report gains a `global` object only when the global ledger holds rows: a database
    // that has never seen a global replays byte-identically to the pre-#20 baseline (#20 a13).
    let mut global_present = false;
    for (i, query) in queries.iter().enumerate() {
        let failed = |side: &str, e: cort::memory_store::LedgerError, done: u64| {
            let why = match e {
                cort::memory_store::LedgerError::RemoteStatement(f) => {
                    format!("remote sql: {}", f.to_json())
                }
                other => format!("{other:?}"),
            };
            format!(
                "query {} of {n} {query:?}: {side} failed after {done} equal: {why}",
                i + 1
            )
        };
        let group = group_of(query);
        let started = Instant::now();
        let base = select_whole_scored_stale_with(
            ledger,
            project,
            query,
            false,
            &[],
            now_ns,
            &project_scores,
            &project_stale,
        )
        .map_err(|e| failed("baseline", e, equal))?;
        let baseline_ms = elapsed_ms(started);
        let started = Instant::now();
        let got = select_search_scored_stale_with(
            ledger,
            project,
            query,
            false,
            &[],
            now_ns,
            &project_scores,
            &project_stale,
        )
        .map_err(|e| failed("replay", e, equal))?;
        let ms = elapsed_ms(started);
        let g = groups.entry(group).or_default();
        g.queries += 1;
        g.baseline_hits += u64::from(!base.ids.is_empty());
        g.partial += u64::from(base.partial);
        g.rows.push(got.rows as u64);
        g.trips.push(got.trips as u64);
        g.ms.push(ms);
        g.baseline_ms.push(baseline_ms);
        g.server_rows_read.push(got.server_rows_read);
        g.baseline_server_rows_read.push(base.server_rows_read);
        // The partial flag is part of the answer: it decides `match: "partial"` in the output.
        if (&got.ids, got.partial) == (&base.ids, base.partial) {
            g.equal += 1;
            equal += 1;
        } else {
            mismatches.push(json!({"query": query, "group": group,
                "baseline": base.ids, "baseline_partial": base.partial,
                "got": got.ids, "partial": got.partial}));
        }
        // The global scope (#20 §4.1/t6): the same two selectors bound to `GLOBAL_PROJECT`,
        // whose component is itself alone. Trips are counted per scope, so ≤2 holds for the
        // global search exactly as for the project search.
        let started = Instant::now();
        let gbase = select_whole_scored_stale_with(
            ledger,
            global,
            query,
            false,
            &[],
            now_ns,
            &global_scores,
            &global_stale,
        )
        .map_err(|e| failed("global-baseline", e, equal))?;
        let gbaseline_ms = elapsed_ms(started);
        global_present |= gbase.rows > 0;
        let started = Instant::now();
        let ggot = select_search_scored_stale_with(
            ledger,
            global,
            query,
            false,
            &[],
            now_ns,
            &global_scores,
            &global_stale,
        )
        .map_err(|e| failed("global-replay", e, equal))?;
        let gms = elapsed_ms(started);
        let g = global_groups.entry(group).or_default();
        g.queries += 1;
        g.baseline_hits += u64::from(!gbase.ids.is_empty());
        g.partial += u64::from(gbase.partial);
        g.rows.push(ggot.rows as u64);
        g.trips.push(ggot.trips as u64);
        g.ms.push(gms);
        g.baseline_ms.push(gbaseline_ms);
        g.server_rows_read.push(ggot.server_rows_read);
        g.baseline_server_rows_read.push(gbase.server_rows_read);
        if (&ggot.ids, ggot.partial) == (&gbase.ids, gbase.partial) {
            g.equal += 1;
            global_equal += 1;
        } else {
            global_mismatches.push(json!({"query": query, "group": group,
                "baseline": gbase.ids, "baseline_partial": gbase.partial,
                "got": ggot.ids, "partial": ggot.partial}));
        }
    }
    if groups.values().all(|g| g.baseline_hits == 0) {
        return Err(
            "every baseline answer is empty: check --memory-project and the aliases".into(),
        );
    }
    let mut out = Map::new();
    for (name, g) in groups {
        out.insert(name.to_string(), group_value(&g));
    }
    let mut doc = json!({
        "report": "recall-sql",
        "memory_project": project,
        "now_ns": i64::try_from(now_ns).map_err(|e| format!("now_ns {now_ns}: {e}"))?,
        "queries": n,
        "skipped_keys": skipped_keys,
        "equal": equal,
        "groups": Value::Object(out),
        "mismatches": mismatches,
    });
    if global_present {
        let mut gout = Map::new();
        for (name, g) in global_groups {
            gout.insert(name.to_string(), group_value(&g));
        }
        doc["global"] = json!({
            "global_project": global,
            "queries": n,
            "equal": global_equal,
            "groups": Value::Object(gout),
            "mismatches": global_mismatches,
        });
    }
    Ok(doc)
}

/// The queries `recall-hits` would replay, in transcript order, one per call, and how many `--keys`
/// calls were left out. No query is an error: a report over nothing would read as a pass.
pub fn transcript_queries(
    dir: &std::path::Path,
    project: &str,
    days: Option<u64>,
    now_ms: i64,
) -> Result<Found, String> {
    let found = queries(dir, Some(project), days, now_ms)?;
    if found.queries.is_empty() {
        let span = days.map_or("all days".to_string(), |d| format!("{d} days"));
        return Err(format!(
            "no recall queries found in {}/{project} over {span}",
            dir.display()
        ));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cort::memory_store::{select_search_with, select_whole_with};
    use cort::remote::{Cell, RemoteDb, RemoteError, SqliteTransport, Transport};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const NS: i128 = 1_000_000_000;
    const DAY: i128 = 86_400 * NS;
    const PROJECT: &str = "p1";
    const ALIAS: &str = "old-p1";
    const URL: &str = "https://unit.test";

    /// One in-memory database behind two clients: the product's `Ledger` and a seeding `RemoteDb`.
    struct Shared(Arc<SqliteTransport>);

    impl Transport for Shared {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, RemoteError> {
            self.0.post(url, body, headers)
        }
    }

    /// What `Tamper` does once its `after`-th request has been answered.
    enum Act {
        /// Run this SQL on the server: the ledger changes between two requests.
        Insert(String),
        /// Answer every later request with a body that is not Hrana: the read fails.
        Break,
        /// Fail this step of the next batch with this SQLite code: the server refuses a statement.
        FailStep(usize, &'static str),
    }

    /// Passes requests through, then acts once `after` of them have been answered.
    struct Tamper {
        inner: Arc<SqliteTransport>,
        posts: AtomicUsize,
        after: usize,
        act: Act,
    }

    impl Transport for Tamper {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, RemoteError> {
            let seen = self.posts.fetch_add(1, Ordering::SeqCst);
            if seen >= self.after {
                if let Act::Break = self.act {
                    return Ok(b"{}".to_vec());
                }
            }
            if seen == self.after {
                if let Act::FailStep(step, code) = self.act {
                    self.inner.fail_next_step(step, code);
                }
            }
            let answer = self.inner.post(url, body, headers)?;
            if seen + 1 == self.after {
                if let Act::Insert(sql) = &self.act {
                    let request = json!({"requests":[
                        {"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]});
                    self.inner
                        .post(url, request.to_string().as_bytes(), headers)
                        .unwrap();
                }
            }
            Ok(answer)
        }
    }

    struct Fixture {
        inner: Arc<SqliteTransport>,
        ledger: Ledger,
        db: RemoteDb,
        now: i128,
    }

    impl Fixture {
        fn new() -> Fixture {
            let inner = Arc::new(SqliteTransport::new().unwrap());
            let ledger =
                Ledger::with_transport(URL, "test", Box::new(Shared(inner.clone()))).unwrap();
            let db = RemoteDb::new(URL, "test", Box::new(Shared(inner.clone()))).unwrap();
            for sql in [
                "CREATE TABLE project_memory (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))",
                "CREATE TABLE project_memory_lifecycle (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))",
                "CREATE TABLE project_aliases (old_project TEXT NOT NULL, new_project TEXT NOT NULL, created_at TEXT NOT NULL, machine TEXT NOT NULL, PRIMARY KEY (old_project, new_project))",
            ] {
                db.execute(sql, vec![]).unwrap();
            }
            let now = i128::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            )
            .unwrap();
            Fixture {
                inner,
                ledger,
                db,
                now,
            }
        }
        /// A ledger over the same database whose transport acts after `after` requests.
        fn tampered(&self, after: usize, act: Act) -> Ledger {
            let tamper = Tamper {
                inner: self.inner.clone(),
                posts: AtomicUsize::new(0),
                after,
                act,
            };
            Ledger::with_transport(URL, "test", Box::new(tamper)).unwrap()
        }
        fn body(&self, id: &str, key: &str, claim: &str, extra: Value) -> Value {
            let mut body = json!({"id":id,"key":key,"claim":claim,
                "source":format!(".cort-unsourced/{id}"),"source_line":1,"source_sha256":"",
                "unsourced":true,"recorded_at":(self.now - 40 * DAY).to_string()});
            for (k, v) in extra.as_object().unwrap() {
                body[k] = v.clone();
            }
            body
        }
        fn insert(&self, table: &str, project: &str, id: &str, body: Value) {
            self.db
                .execute(
                    &format!("INSERT INTO {table} VALUES (?, ?, ?)"),
                    vec![
                        Cell::Text(project.into()),
                        Cell::Text(id.into()),
                        Cell::Text(body.to_string()),
                    ],
                )
                .unwrap();
        }
        fn entry_in(&self, project: &str, id: &str, key: &str, claim: &str, extra: Value) {
            let body = self.body(id, key, claim, extra);
            self.insert("project_memory", project, id, body);
        }
        fn entry(&self, id: &str, key: &str, claim: &str) {
            self.entry_in(PROJECT, id, key, claim, json!({}));
        }
        fn life(&self, id: &str, kind: &str, entry: Option<&str>, days_ago: i128) {
            self.life_in(PROJECT, id, kind, entry, days_ago);
        }
        fn life_in(
            &self,
            project: &str,
            id: &str,
            kind: &str,
            entry: Option<&str>,
            days_ago: i128,
        ) {
            let body = json!({"id":id,"kind":kind,"entry":entry,
                "recorded_at":(self.now - days_ago * DAY).to_string()});
            self.insert("project_memory_lifecycle", project, id, body);
        }
        /// The global scope's ids for `query` through the whole read (the baseline the
        /// global replay is graded against), hidden entries left out.
        fn global_baseline(&self, query: &str) -> (Vec<String>, bool) {
            let s = select_whole_with(
                &self.ledger,
                cort::memory_store::global_project(),
                query,
                false,
                &[],
                self.now,
            )
            .unwrap();
            (s.ids, s.partial)
        }
        fn baseline(&self, query: &str) -> (Vec<String>, bool) {
            self.baseline_with(query, false)
        }
        fn baseline_with(&self, query: &str, include_hidden: bool) -> (Vec<String>, bool) {
            let s = select_whole_with(&self.ledger, PROJECT, query, include_hidden, &[], self.now)
                .unwrap();
            (s.ids, s.partial)
        }
        /// A lifecycle event with a body beyond `life`'s shape (2b `parent`/`tag` rows,
        /// a `+`-prefixed `recorded_at`, ...), inserted verbatim.
        fn life_body(&self, id: &str, body: Value) {
            self.insert("project_memory_lifecycle", PROJECT, id, body);
        }
        fn life_body_in(&self, project: &str, id: &str, body: Value) {
            self.insert("project_memory_lifecycle", project, id, body);
        }
        /// Both selectors bound to `project` for one query under `tags` (2b t6): the seeded
        /// groups grade exactly these, as the transcript replay grades the `&[]` pair.
        fn tagged_pair(
            &self,
            project: &str,
            query: &str,
            include_hidden: bool,
            tags: &[cort::memory_lifecycle::TagFilter],
        ) -> (cort::memory_store::Selection, cort::memory_store::Selection) {
            let whole =
                select_whole_with(&self.ledger, project, query, include_hidden, tags, self.now)
                    .unwrap();
            let search =
                select_search_with(&self.ledger, project, query, include_hidden, tags, self.now)
                    .unwrap();
            (whole, search)
        }
        fn tagged_pair_project(
            &self,
            query: &str,
            include_hidden: bool,
            tags: &[cort::memory_lifecycle::TagFilter],
        ) -> (cort::memory_store::Selection, cort::memory_store::Selection) {
            self.tagged_pair(PROJECT, query, include_hidden, tags)
        }
        /// Both scored selectors over `project` for one query (2c §4.2 as amended 2026-12-15):
        /// one score map from the shipped bounded read, threaded into both sides alike.
        fn scored_pair(
            &self,
            project: &str,
            query: &str,
        ) -> (cort::memory_store::Selection, cort::memory_store::Selection) {
            let (scores, stale) = project_strength_and_stale(&self.ledger, project, self.now);
            let whole = select_whole_scored_stale_with(
                &self.ledger,
                project,
                query,
                false,
                &[],
                self.now,
                &scores,
                &stale,
            )
            .unwrap();
            let search = select_search_scored_stale_with(
                &self.ledger,
                project,
                query,
                false,
                &[],
                self.now,
                &scores,
                &stale,
            )
            .unwrap();
            (whole, search)
        }
        fn seed_use(&self, project: &str, entry: &str, days_ago: i128, kind: &str) {
            self.db
                .execute(
                    "CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind))",
                    vec![],
                )
                .unwrap();
            let day = cort::memory_tiers::utc_iso(self.now - days_ago * DAY)[..10].to_string();
            self.db
                .execute(
                    &format!("INSERT OR IGNORE INTO project_memory_use VALUES ('{project}', '{entry}', '{day}', '{kind}')"),
                    vec![],
                )
                .unwrap();
        }
        fn report(&self, queries: &[&str]) -> Result<Value, String> {
            let queries: Vec<String> = queries.iter().map(|q| q.to_string()).collect();
            report(&self.ledger, PROJECT, &queries, 0, self.now)
        }
    }

    /// Rows in `fixture()`: 15 memory rows (12 under the project, 3 under the alias) and 3
    /// lifecycle rows.
    const MEMORY_ROWS: u64 = 15;
    const LIFECYCLE_ROWS: u64 = 3;

    /// An alias pair with a supersession across it, a resolution, a conflict pair, and lifecycle
    /// on with a dropped and an archived entry, each the only full match of a query.
    fn fixture() -> Fixture {
        let f = Fixture::new();
        f.db.execute(
            "INSERT INTO project_aliases VALUES (?, ?, '1', 'm')",
            vec![Cell::Text(ALIAS.into()), Cell::Text(PROJECT.into())],
        )
        .unwrap();
        f.entry("a1000001", "deploy-notes", "nuc runs the deploy notes");
        f.entry_in(ALIAS, "o1000001", "部署", "部署 在 nuc 上執行", json!({}));
        f.entry_in(
            ALIAS,
            "s1000001",
            "rollout",
            "rollout waits on nuc",
            json!({}),
        );
        f.entry_in(
            PROJECT,
            "s1000002",
            "rollout",
            "rollout moved to thinkpad",
            json!({"supersedes":"s1000001"}),
        );
        f.entry("r1000001", "recall-timeout", "timeout is 3800 ms");
        f.entry("r1000002", "recall-timeout", "timeout is 4300 ms");
        f.entry_in(
            PROJECT,
            "r1000003",
            "recall-timeout",
            "timeout stays 3800 ms after measuring",
            json!({"resolves":["r1000001","r1000002"]}),
        );
        f.entry("c1000001", "split-key", "alpha split current side");
        f.entry_in(
            ALIAS,
            "c1000002",
            "split-key",
            "beta split alias side",
            json!({}),
        );
        f.entry("m1000001", "cfg:timeout", "the cfg value");
        f.entry("m1000002", "50%_done", "literal percent and underscore");
        f.entry("m1000003", "café", "accented key in the ledger");
        // Recorded after the switch-on, so short-term: `drop` applies only to those.
        let short = json!({"recorded_at": (f.now - 20 * DAY).to_string()});
        f.entry_in(
            PROJECT,
            "d1000001",
            "gone",
            "deploy plan dropped",
            short.clone(),
        );
        f.entry_in(PROJECT, "d1000002", "half", "plan alpha", short);
        f.entry("x1000001", "shelf", "shelved gamma archived");
        f.life("l1", "on", None, 30);
        f.life("l2", "drop", Some("d1000001"), 10);
        f.life("l3", "archive", Some("x1000001"), 10);
        f
    }

    const QUERIES: [&str; 14] = [
        "deploy",
        "deploy plan",
        "部署",
        "部署 nuc",
        "café 部署",
        "timeout 3800",
        "cfg:timeout",
        "50%_done",
        "alpha beta",
        "rollout",
        "shelved gamma",
        "zzz qqq",
        "split",
        "",
    ];

    /// 2c §4.2 as amended 2026-12-15 (owner reversal of D4): both scored selectors rank the
    /// seeded same-tier pair by strength and still agree with each other; the unscored pair
    /// keeps the pre-amendment key order, so the flip is the score's doing, not a fixture quirk.
    #[test]
    fn scored_replay_ranks_by_strength_on_both_selectors() {
        let f = fixture();
        f.entry("aaa00001", "aaa-scored-key", "scoreneedle claim");
        f.entry("zzz00001", "zzz-scored-key", "scoreneedle claim");
        let (whole, _) = f.scored_pair(PROJECT, "scoreneedle");
        assert_eq!(
            whole.ids,
            ["aaa00001", "zzz00001"],
            "no use rows: today's order"
        );
        for days_ago in [1, 2, 3] {
            f.seed_use(PROJECT, "zzz00001", days_ago, "use");
        }
        let (whole, search) = f.scored_pair(PROJECT, "scoreneedle");
        assert_eq!(whole.ids, ["zzz00001", "aaa00001"], "{whole:?}");
        assert_eq!(
            (search.ids, search.partial),
            (whole.ids, whole.partial),
            "replay grades the shipped ordering"
        );
        assert!((1..=2).contains(&search.trips), "trips {}", search.trips);
        // The transcript replay itself (scores threaded through `report`) still grades equal
        // on this ledger, now under the scored ordering.
        let report = f.report(&["scoreneedle"]).unwrap();
        assert_eq!(report["equal"], 1, "{report}");
        assert!(
            report["mismatches"].as_array().unwrap().is_empty(),
            "{report}"
        );
    }

    /// Visibility degrade (2026-12-16): a long-quiet-expired hit (switch on 80d ago,
    /// recorded 70d ago, one `use` 65d ago so it outscores the fresh hit) is demoted
    /// below the fresh hit on BOTH scored selectors alike, and the transcript replay
    /// (`report`, threading `project_strength_and_stale`) still grades equal.
    #[test]
    fn scored_stale_replay_demotes_a_long_quiet_expired_hit_on_both_selectors() {
        let f = Fixture::new();
        f.life("on1", "on", None, 80);
        f.entry_in(
            PROJECT,
            "fresh001",
            "aaa-fresh",
            "staleneedle claim",
            json!({"recorded_at": (f.now - DAY).to_string()}),
        );
        f.entry_in(
            PROJECT,
            "stale001",
            "zzz-stale",
            "staleneedle claim",
            json!({"recorded_at": (f.now - 70 * DAY).to_string()}),
        );
        f.seed_use(PROJECT, "stale001", 65, "use");
        // Shipped parity point: the stale set names exactly the quiet entry.
        let (_, stale) = project_strength_and_stale(&f.ledger, PROJECT, f.now);
        assert!(stale.contains("stale001"), "{stale:?}");
        assert!(!stale.contains("fresh001"), "{stale:?}");
        let (whole, search) = f.scored_pair(PROJECT, "staleneedle");
        assert_eq!(whole.ids, ["fresh001", "stale001"], "{whole:?}");
        assert_eq!(
            (search.ids, search.partial),
            (whole.ids, whole.partial),
            "replay grades the shipped demotion"
        );
        let report = f.report(&["staleneedle"]).unwrap();
        assert_eq!(report["equal"], 1, "{report}");
        assert!(
            report["mismatches"].as_array().unwrap().is_empty(),
            "{report}"
        );
    }

    #[test]
    fn replay_equals_baseline_on_fixture() {
        let f = fixture();
        // The fixture is not vacuous: the alias row is read, the hidden full matches leave their
        // queries partial, and the superseded and resolved rows stay out.
        assert_eq!(f.baseline("部署").0, ["o1000001"]);
        let (mut ids, partial) = f.baseline("deploy plan");
        ids.sort();
        assert_eq!(
            (ids, partial),
            (vec!["a1000001".into(), "d1000002".into()], true)
        );
        assert_eq!(
            f.baseline_with("deploy plan", true),
            (vec!["d1000001".into()], false)
        );
        assert!(f.baseline("shelved gamma").0.is_empty());
        assert_eq!(f.baseline_with("shelved gamma", true).0, ["x1000001"]);
        assert_eq!(f.baseline("rollout").0, ["s1000002"]);
        assert_eq!(f.baseline("timeout 3800").0, ["r1000003"]);
        assert!(f.baseline("café 部署").1);

        let r = f.report(&QUERIES).unwrap();
        assert_eq!(r["report"], "recall-sql");
        assert_eq!(r["memory_project"], PROJECT);
        assert_eq!(r["queries"], QUERIES.len());
        assert_eq!(r["equal"], QUERIES.len());
        assert_eq!(r["now_ns"], json!(i64::try_from(f.now).unwrap()));
        assert_eq!(r["mismatches"], json!([]), "{r:#}");
        // No global rows were seeded: the report is byte-identical to the pre-#20 baseline,
        // no `global` object at all (#20 a13).
        assert!(r.get("global").is_none(), "{r:#}");
        // 2b §4.4/a20: no statement-kind field joins the success-path report — trips and
        // server_rows_read already carry the tree statement's presence and cost.
        assert!(!r.to_string().contains("statement_kind"), "{r:#}");
        for g in r["groups"].as_object().unwrap().values() {
            let mut keys: Vec<&str> = g.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "baseline_hits",
                    "baseline_ms",
                    "baseline_server_rows_read",
                    "equal",
                    "ms",
                    "partial",
                    "queries",
                    "rows",
                    "server_rows_read",
                    "trips"
                ],
                "{g}"
            );
        }
        let groups = r["groups"].as_object().unwrap();
        assert_eq!(
            groups.keys().map(String::as_str).collect::<Vec<_>>(),
            ["cjk", "english", "identifier"]
        );
        let (mut total, mut hits, mut partials) = (0, 0, 0);
        for (name, g) in groups {
            assert_eq!(g["equal"], g["queries"], "{name}: {g}");
            for field in [
                "rows",
                "trips",
                "server_rows_read",
                "baseline_server_rows_read",
            ] {
                assert!(
                    g[field]["sum"].as_u64().unwrap() >= g[field]["max"].as_u64().unwrap(),
                    "{name} {field}: {g}"
                );
            }
            for field in ["ms", "baseline_ms"] {
                assert!(g[field]["max"].as_u64().unwrap() >= g[field]["p50"].as_u64().unwrap());
            }
            // Every whole read returns every memory and lifecycle row, and the in-memory
            // server's counter is returned rows.
            assert_eq!(
                g["baseline_server_rows_read"]["max"],
                MEMORY_ROWS + LIFECYCLE_ROWS
            );
            total += g["queries"].as_u64().unwrap();
            hits += g["baseline_hits"].as_u64().unwrap();
            partials += g["partial"].as_u64().unwrap();
        }
        assert_eq!(total, QUERIES.len() as u64);
        // The group counts agree with the baseline asked directly.
        let direct: Vec<(Vec<String>, bool)> = QUERIES.iter().map(|q| f.baseline(q)).collect();
        assert_eq!(
            hits,
            direct.iter().filter(|(ids, _)| !ids.is_empty()).count() as u64
        );
        assert_eq!(partials, direct.iter().filter(|(_, p)| *p).count() as u64);
        assert!(hits >= 10 && partials >= 3, "{hits} {partials}");
        // "deploy plan" fully matches only a dropped entry, which SQL returns and the client hides:
        // the product resends without the stage-2 gate.
        assert_eq!(groups["english"]["trips"]["max"], 2);

        // One query alone, every figure exact: one stage-1 row (no stage 2 for one term), one
        // trip, and the whole read's 15 + 3 rows.
        let one = f.report(&["cfg:timeout"]).unwrap();
        let g = &one["groups"]["identifier"];
        assert_eq!(g["rows"], json!({"sum": 1, "max": 1}));
        assert_eq!(g["trips"], json!({"sum": 1, "max": 1}));
        assert_eq!(
            (g["baseline_hits"].clone(), g["partial"].clone()),
            (json!(1), json!(0))
        );
        let whole = MEMORY_ROWS + LIFECYCLE_ROWS;
        assert_eq!(
            g["baseline_server_rows_read"],
            json!({"sum": whole, "max": whole})
        );
        assert!(g["server_rows_read"]["sum"].as_u64().unwrap() >= 1);
    }

    /// Seed the global namespace: a visible lesson, an archived one and a wrong-marked one,
    /// each the only full match of its query inside the global scope, plus six more sharing
    /// "deploy" (the product caps merged global hits at 5/query; the replay grades the
    /// uncapped selectors, whose equality implies capped equality downstream). Returns the
    /// seeded global ids.
    fn seed_globals(f: &Fixture) -> Vec<String> {
        let global = cort::memory_store::global_project();
        let origin = json!({"origin_project": PROJECT});
        f.entry_in(
            global,
            "g1000001",
            "global-deploy",
            "deploy global lesson",
            origin.clone(),
        );
        f.entry_in(
            global,
            "g1000002",
            "shelved-global",
            "shelved gamma global archived",
            origin.clone(),
        );
        f.entry_in(
            global,
            "g1000003",
            "wrong-global",
            "wrongpath evidence global wrong",
            origin,
        );
        let mut ids = vec![
            "g1000001".to_string(),
            "g1000002".to_string(),
            "g1000003".to_string(),
        ];
        for i in 1..=6 {
            let id = format!("g200000{i}");
            f.entry_in(
                global,
                &id,
                &format!("deploy-extra-{i}"),
                &format!("deploy extra global number {i}"),
                json!({}),
            );
            ids.push(id);
        }
        f.life_in(global, "gl1", "on", None, 30);
        f.life_in(global, "gl2", "archive", Some("g1000002"), 10);
        f.life_in(global, "gl3", "wrong", Some("g1000003"), 10);
        ids
    }

    #[test]
    fn global_replay_equals_global_baseline_and_leaves_project_groups_alone() {
        let f = fixture();
        let queries = [
            "deploy",
            "shelved gamma",
            "wrongpath evidence",
            "deploy zzzqqq",
        ];
        let before = f.report(&queries).unwrap();
        assert!(before.get("global").is_none(), "{before:#}");
        seed_globals(&f);
        // The seeded hidden globals leave their queries partial/empty globally, exactly as
        // hidden project entries do in the project scope.
        assert_eq!(f.global_baseline("shelved gamma").0, Vec::<String>::new());
        assert_eq!(
            f.global_baseline("wrongpath evidence").0,
            Vec::<String>::new()
        );
        assert!(f.global_baseline("deploy zzzqqq").1);
        assert_eq!(f.global_baseline("deploy").0.len(), 7);

        let r = f.report(&queries).unwrap();
        // Project groups are byte-identical with globals seeded (#20 a13): the merge never
        // reaches this scope's answer. Timings differ run to run and are stripped before
        // comparing; every count is exact.
        fn untimed(groups: &Value) -> Value {
            let mut groups = groups.clone();
            for g in groups.as_object_mut().unwrap().values_mut() {
                let g = g.as_object_mut().unwrap();
                g.remove("ms");
                g.remove("baseline_ms");
            }
            groups
        }
        assert_eq!(untimed(&r["groups"]), untimed(&before["groups"]), "{r:#}");
        assert_eq!(r["mismatches"], before["mismatches"]);
        assert_eq!(r["equal"], before["equal"]);
        let global = &r["global"];
        assert_eq!(
            global["global_project"],
            cort::memory_store::global_project()
        );
        assert_eq!(global["queries"], queries.len());
        assert_eq!(global["equal"], queries.len(), "{global:#}");
        assert_eq!(global["mismatches"], json!([]));
        let groups = global["groups"].as_object().unwrap();
        let (mut total, mut hits, mut partials) = (0, 0, 0);
        for (name, g) in groups {
            assert_eq!(g["equal"], g["queries"], "global {name}: {g}");
            // Trips ≤2 per scope (#20 a13): the global search spends at most two, counted
            // apart from the project search's.
            assert!(
                g["trips"]["max"].as_u64().unwrap() <= 2,
                "global {name} trips: {g}"
            );
            total += g["queries"].as_u64().unwrap();
            hits += g["baseline_hits"].as_u64().unwrap();
            partials += g["partial"].as_u64().unwrap();
        }
        assert_eq!(total, queries.len() as u64);
        assert_eq!(hits, 2, "{global:#}"); // "deploy" full, "deploy zzzqqq" partial
                                           // The other three queries match no visible global in full: the two whose only full
                                           // matches are hidden (archived, wrong-marked) answer partial exactly as their
                                           // project-scope counterparts do.
        assert_eq!(partials, 3, "{global:#}");
    }

    /// Seed the project scope's 2c groups (t7, §6.2/a5/a16): a wrong-marked entry that is the
    /// only full match of its query, a partial sibling sharing one term, and an entry archived
    /// then restored. The wrong row carries its evidence quote like a real `mark-wrong` writes.
    fn seed_project_wrong_and_restored(f: &Fixture) {
        f.entry(
            "w1000001",
            "wrongpathproj",
            "wrongpath evidence project wrong",
        );
        f.entry("p1000001", "wrongpath-partial", "wrongpath partial sibling");
        f.entry("t1000001", "revived", "revived restored visible");
        let wrong = json!({"id":"lw1","kind":"wrong","entry":"w1000001",
            "recorded_at":(f.now - 10 * DAY).to_string(),"quote":"the claim is wrong"});
        f.insert("project_memory_lifecycle", PROJECT, "lw1", wrong);
        f.life("lt1", "archive", Some("t1000001"), 20);
        f.life("lt2", "restore", Some("t1000001"), 10);
    }

    #[test]
    fn project_wrong_restored_and_malformed_wrong_replay_equal() {
        let f = fixture();
        seed_project_wrong_and_restored(&f);
        // a16: the query whose only full-term match is wrong-marked falls through to its
        // partial sibling, the wrong entry still absent; with hidden entries included it is
        // the full answer. The restored entry is visible again (a5's restored arm).
        assert_eq!(
            f.baseline("wrongpath evidence"),
            (vec!["p1000001".to_string()], true)
        );
        assert_eq!(
            f.baseline_with("wrongpath evidence", true),
            (vec!["w1000001".to_string()], false)
        );
        assert_eq!(
            f.baseline("revived restored"),
            (vec!["t1000001".to_string()], false)
        );

        let queries = ["wrongpath evidence", "revived restored", "deploy"];
        let r = f.report(&queries).unwrap();
        assert_eq!(r["equal"], queries.len(), "{r:#}");
        assert_eq!(r["mismatches"], json!([]));
        // The SQL screen excludes the wrong entry in the same trip (2c §6.2): no resend.
        assert_eq!(r["groups"]["english"]["trips"]["max"], 1, "{r:#}");

        // a5's malformed arm: a `wrong` row whose quote is not a string. The SQL screen reads
        // it as wrong and excludes the entry; the client fold counts it unreadable and leaves
        // the entry visible — the disagreement resends (trips ≤ 2) and both sides then agree
        // the entry is visible, fold being the authority.
        f.entry("b1000001", "malformedcase", "malformedcase evidence here");
        let bad = json!({"id":"lw2","kind":"wrong","entry":"b1000001",
            "recorded_at":(f.now - 10 * DAY).to_string(),"quote":123});
        f.insert("project_memory_lifecycle", PROJECT, "lw2", bad);
        assert_eq!(
            f.baseline("malformedcase evidence"),
            (vec!["b1000001".to_string()], false)
        );
        let queries = [
            "wrongpath evidence",
            "revived restored",
            "deploy",
            "malformedcase evidence",
        ];
        let r = f.report(&queries).unwrap();
        assert_eq!(r["equal"], queries.len(), "{r:#}");
        assert_eq!(r["mismatches"], json!([]));
        assert_eq!(r["groups"]["english"]["trips"]["max"], 2, "{r:#}");
    }

    fn tf(name: &str, value: Option<&str>) -> cort::memory_lifecycle::TagFilter {
        cort::memory_lifecycle::TagFilter {
            name: name.to_string(),
            value: value.map(str::to_string),
        }
    }

    /// 2b t6 (§4.4/a20): seed the throwaway fixture with parent/tag events — a two-step
    /// supersession chain under a decoy root (a12), a tagged child, the a13 gate pair
    /// (an untagged full match, a tagged partial), derived-tag entries (a sourced one
    /// beside an unsourced one carrying the synthetic path), a frozen-tags hidden entry
    /// and a wrong-marked tagged entry with a tagged partial sibling. Lifecycle `on` is
    /// the base fixture's.
    fn seed_tag_tree(f: &Fixture) {
        let recent = json!({"recorded_at": (f.now - 20 * DAY).to_string()});
        f.entry_in(
            PROJECT,
            "root0001",
            "tree-root",
            "rootclaim word",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "decoy001",
            "decoy-root",
            "decoyroot word",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "dead0001",
            "parent-one",
            "deadparent word",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "mid00002",
            "parent-one",
            "midparent word",
            json!({"recorded_at": (f.now - 19 * DAY).to_string(), "supersedes": "dead0001"}),
        );
        f.entry_in(
            PROJECT,
            "live0003",
            "parent-one",
            "thirdparentword claim",
            json!({"recorded_at": (f.now - 18 * DAY).to_string(), "supersedes": "mid00002"}),
        );
        f.entry_in(
            PROJECT,
            "kid00001",
            "needlechild-key",
            "needlechild claim here",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "visx0001",
            "visible-child",
            "visiblekid claim",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "hidx0001",
            "hidden-child",
            "hiddenkid claim",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "grdx0001",
            "grandchild-x",
            "grandkid claim",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "gate0001",
            "gate-full",
            "alpha beta graphed",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "gate0002",
            "gate-part",
            "alpha gamma graphed",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "src00001",
            "derived-src",
            "derivedcase sourced here",
            json!({"recorded_at": (f.now - 20 * DAY).to_string(), "unsourced": false,
                   "source": "docs/deploy.md", "recorded_machine": "nuc1"}),
        );
        f.entry_in(
            PROJECT,
            "uns00001",
            "derived-uns",
            "derivedcase unsourced here",
            json!({"recorded_at": (f.now - 20 * DAY).to_string(),
                   "recorded_machine": "nuc1"}),
        );
        f.entry_in(
            PROJECT,
            "frz00001",
            "frozen-key",
            "frozencase hidden here",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "wrg00001",
            "wrongtag-key",
            "wrongtag evidence here",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "wrg00002",
            "wrongtag-part",
            "wrongtag partial here",
            recent,
        );
        let parent_event = |id: &str, child: &str, parent: &str, days_ago: i128| {
            f.life_body(
                id,
                json!({"id": id, "kind": "parent", "entry": child, "parent": parent,
                       "recorded_at": (f.now - days_ago * DAY).to_string()}),
            );
        };
        parent_event("pe000001", "dead0001", "decoy001", 25);
        parent_event("pe000002", "live0003", "root0001", 24);
        parent_event("pe000003", "kid00001", "dead0001", 23);
        parent_event("pe000004", "hidx0001", "live0003", 22);
        parent_event("pe000005", "visx0001", "live0003", 22);
        parent_event("pe000006", "grdx0001", "hidx0001", 22);
        let tag_event = |id: &str, entry_id: &str, name: &str, value: &str, days_ago: i128| {
            f.life_body(
                id,
                json!({"id": id, "kind": "tag", "entry": entry_id, "tag": name,
                       "value": value,
                       "recorded_at": (f.now - days_ago * DAY).to_string()}),
            );
        };
        tag_event("pt000001", "kid00001", "area", "deploy", 15);
        tag_event("pt000002", "kid00001", "env", "prod", 15);
        tag_event("pt000003", "gate0002", "area", "deploy", 15);
        tag_event("pt000004", "frz00001", "area", "frozen", 19);
        tag_event("pt000005", "wrg00001", "area", "deploy", 15);
        tag_event("pt000006", "wrg00002", "area", "deploy", 15);
        f.life("pa000001", "archive", Some("hidx0001"), 21);
        f.life("pa000002", "archive", Some("frz00001"), 18);
        f.life_body(
            "pw000001",
            json!({"id": "pw000001", "kind": "wrong", "entry": "wrg00001",
                   "recorded_at": (f.now - 10 * DAY).to_string(), "quote": "the claim is wrong"}),
        );
    }

    /// Whole-vs-search parity for one seeded 2b group (a20): ids, the partial flag and the
    /// shipped display decoration all equal, trips ≤2 per scope, and the search's
    /// `server_rows_read` reported (§4.4: rows-read is reported, not gated, and the tree
    /// statement's cost must stay visible in it).
    fn assert_tag_parity(
        f: &Fixture,
        query: &str,
        include_hidden: bool,
        tags: &[cort::memory_lifecycle::TagFilter],
    ) -> (cort::memory_store::Selection, cort::memory_store::Selection) {
        let (whole, search) = f.tagged_pair_project(query, include_hidden, tags);
        assert_eq!(
            (&search.ids, search.partial, &search.display),
            (&whole.ids, whole.partial, &whole.display),
            "{query:?} hidden={include_hidden} tags={tags:?}"
        );
        assert_eq!(whole.display.len(), whole.ids.len(), "{query:?}");
        assert_eq!(whole.trips, 1, "{query:?}");
        assert!(
            (1..=2).contains(&search.trips),
            "{query:?} search trips {}",
            search.trips
        );
        assert!(
            search.server_rows_read.is_some(),
            "{query:?} search server_rows_read must be reported, not hidden"
        );
        (whole, search)
    }

    #[test]
    fn tag_filter_groups_replay_equal_on_both_selectors() {
        let f = fixture();
        seed_tag_tree(&f);
        // AND semantics (§4.2/D2): both tags stand on the child; one wrong value empties it.
        let (w, _) = assert_tag_parity(
            &f,
            "needlechild",
            false,
            &[tf("area", Some("deploy")), tf("env", Some("prod"))],
        );
        assert_eq!(w.ids, ["kid00001"]);
        let (w, _) = assert_tag_parity(
            &f,
            "needlechild",
            false,
            &[tf("area", Some("deploy")), tf("env", Some("staging"))],
        );
        assert!(w.ids.is_empty() && !w.partial, "{w:?}");
        // Bare name matches any value; values match exactly (case included, a9's value arm).
        let (w, _) = assert_tag_parity(&f, "needlechild", false, &[tf("area", None)]);
        assert_eq!(w.ids, ["kid00001"]);
        let (w, _) = assert_tag_parity(&f, "needlechild", false, &[tf("area", Some("Deploy"))]);
        assert!(w.ids.is_empty(), "{w:?}");
        // A filter matching nothing is a group with zero hits on both sides, still equal.
        let (w, _) = assert_tag_parity(&f, "deploy", false, &[tf("area", Some("nope"))]);
        assert!(w.ids.is_empty() && !w.partial, "{w:?}");
        // Derived tags (a14): sourced `source=` and bare `source` match only the sourced
        // entry; the unsourced entry's synthetic `.cort-unsourced/{id}` path never matches.
        for tags in [
            vec![tf("source", Some("docs/deploy.md"))],
            vec![tf("source", None)],
        ] {
            let (w, _) = assert_tag_parity(&f, "derivedcase", false, &tags);
            assert_eq!(w.ids, ["src00001"], "{tags:?}");
        }
        let (w, _) = assert_tag_parity(
            &f,
            "derivedcase",
            false,
            &[tf("source", Some(".cort-unsourced/uns00001"))],
        );
        assert!(w.ids.is_empty(), "{w:?}");
        let (w, _) = assert_tag_parity(&f, "derivedcase", false, &[tf("machine", Some("nuc1"))]);
        assert_eq!(w.ids, ["src00001", "uns00001"], "{w:?}");
        // Frozen hidden tags (§2.1): tagged, then archived — filterable only with --all.
        let (w, _) = assert_tag_parity(&f, "frozencase", true, &[tf("area", Some("frozen"))]);
        assert_eq!(w.ids, ["frz00001"]);
        let (w, _) = assert_tag_parity(&f, "frozencase", false, &[tf("area", Some("frozen"))]);
        assert!(w.ids.is_empty(), "{w:?}");
        // Wrong+tag composition: the wrong-marked full match stays out without --all, its
        // tagged partial sibling answers; with --all the wrong entry is the full answer.
        let (w, _) = assert_tag_parity(
            &f,
            "wrongtag evidence",
            false,
            &[tf("area", Some("deploy"))],
        );
        assert_eq!(
            (w.ids.as_slice(), w.partial),
            (["wrg00002".to_string()].as_slice(), true)
        );
        let (w, _) =
            assert_tag_parity(&f, "wrongtag evidence", true, &[tf("area", Some("deploy"))]);
        assert_eq!(w.ids, ["wrg00001"]);
        assert!(!w.partial);
    }

    /// a13 (§4.4 gate case): stage 1's only full match is tag-excluded, so the trip must
    /// resend ungated and return the tagged partial candidate — trips ≤2, where the
    /// untagged control stays at one trip on the stage-1 hit.
    #[test]
    fn tag_gate_case_resends_ungated_for_a_tagged_partial() {
        let f = fixture();
        seed_tag_tree(&f);
        let (whole, search) = f.tagged_pair_project("alpha beta", false, &[]);
        assert_eq!(whole.ids, ["gate0001"]);
        assert_eq!(search.trips, 1, "untagged control: the gate stays shut");
        let (whole, search) =
            assert_tag_parity(&f, "alpha beta", false, &[tf("area", Some("deploy"))]);
        assert_eq!(whole.ids, ["gate0002"]);
        assert!(whole.partial);
        assert_eq!(search.trips, 2, "tag-excluded stage-1 hit must resend");
    }

    /// a12/a18 through the selectors: the child's declared parent is the dead first link
    /// of a two-step supersession chain; the shown parent is the active successor's key
    /// and the path roots at that successor's own parent — the decoy root a one-step or
    /// merged-selection fetch would name. Tree rows never enter the selection, and the
    /// parent's `children` counts visible effective children only (a17).
    #[test]
    fn tree_display_groups_replay_two_step_chain_parity() {
        let f = fixture();
        seed_tag_tree(&f);
        let (whole, search) = assert_tag_parity(&f, "needlechild", false, &[]);
        assert_eq!(
            whole.ids,
            ["kid00001"],
            "tree rows must not pollute selection"
        );
        assert_eq!(search.trips, 1);
        let d = &whole.display[0];
        assert_eq!(d.parent.as_deref(), Some("parent-one"), "{d:?}");
        assert_eq!(
            d.path.as_deref(),
            Some("tree-root > parent-one > needlechild-key"),
            "{d:?}"
        );
        assert_eq!(d.children, None, "{d:?}");
        let (whole, _) = assert_tag_parity(&f, "thirdparentword", false, &[]);
        assert_eq!(whole.ids, ["live0003"]);
        let d = &whole.display[0];
        assert_eq!(d.parent.as_deref(), Some("tree-root"), "{d:?}");
        assert_eq!(d.path.as_deref(), Some("tree-root > parent-one"), "{d:?}");
        // Visible child + grandchild re-parented past the hidden middle + the needle
        // child resolved through the chain; the hidden child itself never counts.
        assert_eq!(d.children, Some(3), "{d:?}");
        // A tag-filtered tree hit decorates identically (§4.4: a hit whose ancestor matches
        // no term still gets its exact path through the selectors).
        let (whole, _) = assert_tag_parity(&f, "needlechild", false, &[tf("area", Some("deploy"))]);
        assert_eq!(
            whole.display[0].path.as_deref(),
            Some("tree-root > parent-one > needlechild-key")
        );
    }

    /// §4.3 canonical disagreement: a `+`-prefixed `recorded_at` on a parent event parses
    /// in the fold but not in the SQL canonical test, so the narrow tree walk stops at a
    /// parent neither answer holds — the trip resends wide (two trips, never a third).
    /// Selections still agree; only the wide answer's display claims nothing beyond the
    /// absent row, exactly as the product shipped in t5.
    #[test]
    fn canonical_disagreement_replay_resends_wide() {
        let f = fixture();
        let recent = json!({"recorded_at": (f.now - 20 * DAY).to_string()});
        f.entry_in(
            PROJECT,
            "canon001",
            "canon-root",
            "canonroot claim",
            recent.clone(),
        );
        f.entry_in(
            PROJECT,
            "canon002",
            "canon-key",
            "disagreeneedle claim",
            recent,
        );
        f.life_body(
            "pe900001",
            json!({"id": "pe900001", "kind": "parent", "entry": "canon002",
                   "parent": "canon001",
                   "recorded_at": format!("+{}", f.now - 25 * DAY)}),
        );
        let (whole, search) = f.tagged_pair_project("disagreeneedle", false, &[]);
        assert_eq!(whole.ids, ["canon002"]);
        assert_eq!(search.ids, whole.ids);
        assert_eq!(search.partial, whole.partial);
        assert_eq!(
            search.trips, 2,
            "canonical disagreement resends wide, never a third trip"
        );
        assert_eq!(whole.display[0].parent.as_deref(), Some("canon-root"));
        assert_eq!(search.display[0].parent, None, "{search:?}");
        assert!(search.server_rows_read.is_some());
    }

    /// #20 t6 pattern with tags/tree on (§4.4): the global scope's selectors, bound to
    /// `GLOBAL_PROJECT`, grade the same way — a tagged global child resolves its parent
    /// inside the global namespace through the global trip's own tree statement.
    #[test]
    fn global_tag_and_tree_groups_replay_equal() {
        let f = fixture();
        let global = cort::memory_store::global_project();
        let recent = json!({"recorded_at": (f.now - 20 * DAY).to_string()});
        f.entry_in(
            global,
            "groot001",
            "global-root",
            "globalroot claim",
            recent.clone(),
        );
        f.entry_in(
            global,
            "gkid0001",
            "global-child",
            "globalneedle claim",
            recent,
        );
        f.life_in(global, "gon00001", "on", None, 30);
        f.life_body_in(
            global,
            "gpe00001",
            json!({"id": "gpe00001", "kind": "parent", "entry": "gkid0001",
                   "parent": "groot001",
                   "recorded_at": (f.now - 25 * DAY).to_string()}),
        );
        f.life_body_in(
            global,
            "gtg00001",
            json!({"id": "gtg00001", "kind": "tag", "entry": "gkid0001", "tag": "area",
                   "value": "deploy",
                   "recorded_at": (f.now - 15 * DAY).to_string()}),
        );
        let tags = [tf("area", Some("deploy"))];
        let (whole, search) = f.tagged_pair(global, "globalneedle", false, &tags);
        assert_eq!(whole.ids, ["gkid0001"]);
        assert_eq!(
            (&search.ids, search.partial, &search.display),
            (&whole.ids, whole.partial, &whole.display)
        );
        assert!(
            (1..=2).contains(&search.trips),
            "global trips {}",
            search.trips
        );
        assert_eq!(whole.display[0].parent.as_deref(), Some("global-root"));
        assert_eq!(
            whole.display[0].path.as_deref(),
            Some("global-root > global-child")
        );
        // And untagged, the same pair is the pre-2b question.
        let (whole2, search2) = f.tagged_pair(global, "globalneedle", false, &[]);
        assert_eq!(whole2.ids, whole.ids);
        assert_eq!(search2.ids, whole.ids);
    }

    /// 2b §4.4/a20: the `tree` statement is named on the replay's error path exactly as
    /// the product names it (success-path kinds stay unreported — §4.4). One-term query:
    /// BEGIN 0, count 1, conflicts 2, screen 3, lifecycle 4, excluded 5, stage1 6,
    /// tree 7.
    #[test]
    fn a_refused_tree_statement_is_named_in_the_error() {
        let f = fixture();
        let queries = vec!["deploy".to_string()];
        // Requests 0-4 are the two scopes' score reads (2c §4.2 as amended; the project use
        // read pays first-touch provisioning), 5 the baseline; request 6 is the replay's trip.
        let ledger = f.tampered(6, Act::FailStep(7, "SQLITE_ERROR"));
        let err = report(&ledger, PROJECT, &queries, 0, f.now).unwrap_err();
        assert_eq!(
            err,
            "query 1 of 1 \"deploy\": replay failed after 0 equal: remote sql: \
             {\"message\":\"SQLITE_ERROR\",\"statement\":6,\
             \"statement_kind\":\"tree\",\"trip\":1}"
        );
    }

    #[test]
    fn a_refused_global_statement_is_named_with_its_kind() {
        let f = fixture();
        seed_globals(&f);
        let queries = vec!["deploy".to_string()];
        // Requests 0-5 are the two scopes' score reads (2c §4.2 as amended; seeded globals
        // pay a global use read too), 6-7 the project pair, 8 the global baseline; request 9
        // is the global replay's trip, whose step 6 is its stage 1.
        let ledger = f.tampered(9, Act::FailStep(6, "SQLITE_ERROR"));
        let err = report(&ledger, PROJECT, &queries, 0, f.now).unwrap_err();
        assert_eq!(
            err,
            "query 1 of 1 \"deploy\": global-replay failed after 1 equal: remote sql: \
             {\"message\":\"SQLITE_ERROR\",\"query\":0,\"statement\":5,\
             \"statement_kind\":\"stage1\",\"trip\":1}"
        );
    }

    #[test]
    fn a_ledger_changed_between_the_two_reads_is_one_mismatch() {
        let f = fixture();
        // Request 5 is "zebra"'s baseline (one pipeline; 0-4 are the scopes' score reads,
        // 2c §4.2 as amended); the row lands before its replay, so only "zebra" sees the two
        // sides disagree. Every later query reads it on both sides.
        let row = f.body("z1000001", "zebra", "zebra crossing", json!({}));
        let sql = format!(
            "INSERT INTO project_memory VALUES ('{PROJECT}', 'z1000001', '{}')",
            row.to_string().replace('\'', "''")
        );
        let ledger = f.tampered(6, Act::Insert(sql));
        let queries: Vec<String> = ["zebra", "deploy", "rollout", "alpha beta"]
            .iter()
            .map(|q| q.to_string())
            .collect();
        let r = report(&ledger, PROJECT, &queries, 0, f.now).unwrap();
        let mismatches = r["mismatches"].as_array().unwrap();
        assert_eq!(mismatches.len(), 1, "{r:#}");
        assert_eq!(
            mismatches[0],
            json!({"query": "zebra", "group": "english", "baseline": [],
                "baseline_partial": false, "got": ["z1000001"], "partial": false})
        );
        let g = &r["groups"]["english"];
        assert_eq!(g["queries"], 4);
        assert_eq!(g["equal"], 3);
        assert_eq!(r["equal"], 3);
    }

    #[test]
    fn a_failing_query_names_its_place_side_and_progress() {
        let f = fixture();
        let queries: Vec<String> = ["deploy", "rollout", "split"]
            .iter()
            .map(|q| q.to_string())
            .collect();
        // Each query takes four requests (project baseline and one-trip replay, then the same
        // pair bound to `GLOBAL_PROJECT`: #20 t6), and requests 0-4 are the scopes' score
        // reads (2c §4.2 as amended), so request 9 is "rollout"'s baseline.
        let ledger = f.tampered(9, Act::Break);
        let err = report(&ledger, PROJECT, &queries, 0, f.now).unwrap_err();
        assert!(
            err.starts_with("query 2 of 3 \"rollout\": baseline failed after 1 equal: "),
            "{err}"
        );
        // The first report provisioned the use table, so this one's score reads are 3 posts
        // (0-2) and "rollout"'s replay is request 8.
        let ledger = f.tampered(8, Act::Break);
        let err = report(&ledger, PROJECT, &queries, 0, f.now).unwrap_err();
        assert!(
            err.starts_with("query 2 of 3 \"rollout\": replay failed after 1 equal: "),
            "{err}"
        );
    }

    #[test]
    fn a_refused_search_statement_is_named_in_the_error() {
        let f = fixture();
        let queries = vec!["deploy".to_string()];
        // Requests 0-4 are the scopes' score reads (2c §4.2 as amended), 5 the baseline;
        // request 6 the replay's trip, whose step 6 is the first query's stage 1 (BEGIN is
        // step 0, then count, conflicts, screen, lifecycle, excluded).
        let ledger = f.tampered(6, Act::FailStep(6, "SQLITE_ERROR"));
        let err = report(&ledger, PROJECT, &queries, 0, f.now).unwrap_err();
        assert_eq!(
            err,
            "query 1 of 1 \"deploy\": replay failed after 0 equal: remote sql: \
             {\"message\":\"SQLITE_ERROR\",\"query\":0,\"statement\":5,\
             \"statement_kind\":\"stage1\",\"trip\":1}"
        );
    }

    #[test]
    fn skipped_keys_calls_are_reported() {
        let f = fixture();
        let queries = vec!["deploy".to_string()];
        let r = report(&f.ledger, PROJECT, &queries, 3, f.now).unwrap();
        assert_eq!(r["skipped_keys"], 3);
        assert_eq!(r["queries"], 1);
    }

    #[test]
    fn nothing_to_grade_is_an_error() {
        let f = fixture();
        assert_eq!(f.report(&[]).unwrap_err(), "no recall queries to replay");
        assert_eq!(
            f.report(&["zzz", "qqq yyy"]).unwrap_err(),
            "every baseline answer is empty: check --memory-project and the aliases"
        );
        // The wrong memory project reads an empty ledger: the same refusal.
        let queries = vec!["deploy".to_string()];
        assert_eq!(
            report(&f.ledger, "not-a-project", &queries, 0, f.now).unwrap_err(),
            "every baseline answer is empty: check --memory-project and the aliases"
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("proj")).unwrap();
        let err = transcript_queries(dir.path(), "proj", Some(7), 0).unwrap_err();
        assert_eq!(
            err,
            format!(
                "no recall queries found in {}/proj over 7 days",
                dir.path().display()
            )
        );
        let err = transcript_queries(dir.path(), "proj", None, 0).unwrap_err();
        assert!(err.ends_with("/proj over all days"), "{err}");
    }

    #[test]
    fn an_unknown_server_counter_makes_the_figure_null() {
        assert_eq!(
            known_sum_max(&[Some(2), Some(3)]),
            json!({"sum": 5, "max": 3})
        );
        assert_eq!(known_sum_max(&[Some(2), None]), Value::Null);
    }

    #[test]
    fn grouping() {
        assert_eq!(group_of("記憶 plan"), "cjk");
        assert_eq!(group_of("memory ledger"), "english");
        assert_eq!(group_of("recall_selection"), "identifier");
        assert_eq!(group_of("a/b"), "identifier");
        assert_eq!(group_of("v4 schema"), "identifier");
        assert_eq!(group_of("cort-evals"), "identifier");
        assert_eq!(group_of("src/x.rs"), "identifier");
    }
}
