//! Store tests for `cort role` (`cort::role_store`): the `project_roles` table, the checked
//! insert, claim/takeover/concurrency, and §3's placement and release authority. The remote is
//! the in-memory Hrana server every other store test uses; identities pass an explicit
//! `--account` so the machine's environment cannot change an answer.

use cort::memory_store::{self, Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use cort::role_store::{self, Identity};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
enum Action {
    /// Forward the post (so it commits), then lose both answers.
    ForwardThenTimeout,
    /// Lose the answer without forwarding: the write never lands.
    TimeoutOnly,
    /// A connect failure: the request never left.
    NeverSent,
    /// Forward the post (so it commits), then land one more role event straight through the
    /// shared connection before returning: another session's write arriving between this
    /// command's read and its re-read, which is the claim race.
    ForwardThenInject { project: String, event: Value },
    /// As `ForwardThenInject`, several rows.
    ForwardThenInjectMany { project: String, events: Vec<Value> },
}

#[derive(Default)]
struct Control {
    posts: usize,
    bodies: Vec<String>,
    next: Vec<(usize, Action)>,
}

struct Wrapped {
    inner: Arc<SqliteTransport>,
    control: Arc<Mutex<Control>>,
}

fn raw_insert(project: &str, event: &Value) -> String {
    format!(
        "INSERT INTO project_roles VALUES ('{project}', '{}', '{}')",
        event["id"].as_str().unwrap(),
        event.to_string().replace('\'', "''")
    )
}

impl Transport for Wrapped {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        let action = {
            let mut control = self.control.lock().unwrap();
            control.posts += 1;
            control
                .bodies
                .push(String::from_utf8_lossy(body).into_owned());
            control
                .next
                .iter()
                .position(|(n, _)| *n == control.posts)
                .map(|index| control.next.remove(index).1)
        };
        match action {
            Some(Action::ForwardThenTimeout) => {
                self.inner.post(url, body, headers)?;
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::NeverSent) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_never_sent();
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::TimeoutOnly) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::ForwardThenInject { project, event }) => {
                let answer = self.inner.post(url, body, headers)?;
                let insert = json!({
                    "requests": [
                        {"type":"execute","stmt":{"sql": raw_insert(&project, &event), "args":[]}},
                        {"type":"close"}
                    ]
                })
                .to_string();
                self.inner.post(url, insert.as_bytes(), headers)?;
                Ok(answer)
            }
            Some(Action::ForwardThenInjectMany { project, events }) => {
                let answer = self.inner.post(url, body, headers)?;
                for event in events {
                    let insert = json!({
                        "requests": [
                            {"type":"execute","stmt":{"sql": raw_insert(&project, &event), "args":[]}},
                            {"type":"close"}
                        ]
                    })
                    .to_string();
                    self.inner.post(url, insert.as_bytes(), headers)?;
                }
                Ok(answer)
            }
            None => self.inner.post(url, body, headers),
        }
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    control: Arc<Mutex<Control>>,
    inner: Arc<SqliteTransport>,
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

impl Fixture {
    fn new() -> Self {
        Self::with_origin("roles")
    }

    fn with_origin(name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let origin = format!("https://example.test/{name}.git");
        for args in [
            vec!["init"],
            vec!["remote", "add", "origin", origin.as_str()],
        ] {
            assert!(Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        }
        let inner = Arc::new(SqliteTransport::new().unwrap());
        let control = Arc::new(Mutex::new(Control::default()));
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Wrapped {
                inner: inner.clone(),
                control: control.clone(),
            }),
        )
        .unwrap();
        let fixture = Self {
            _temp: temp,
            ledger,
            control,
            inner,
        };
        // Provision every table once, so the post offsets the race test arms are stable.
        role_store::who_with(fixture.root(), &fixture.ledger).unwrap();
        fixture
    }

    fn root(&self) -> &Path {
        self._temp.path()
    }

    fn arm(&self, offset: usize, action: Action) {
        let mut control = self.control.lock().unwrap();
        let post = control.posts + offset;
        control.next.push((post, action));
    }

    fn posts(&self) -> usize {
        self.control.lock().unwrap().posts
    }

    fn query(&self, sql: &str) -> Result<Vec<Value>, String> {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&response).unwrap();
        if value["results"][0]["type"] != "ok" {
            return Err(value.to_string());
        }
        Ok(value["results"][0]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    fn events(&self) -> Vec<Value> {
        self.query("SELECT body FROM project_roles")
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row[0]["value"].as_str().unwrap()).unwrap())
            .collect()
    }

    fn kinds(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }

    /// Writes one event straight through the fixture's transport, as other tests seed rows.
    fn insert_event(&self, event: &Value) {
        let project = memory_store::project(self.root()).unwrap();
        self.query(&raw_insert(&project, event)).unwrap();
    }

    fn identity(&self, session: &str) -> Identity {
        Identity::new(Some(session), Some("glm-5.3"), Some("test-account")).unwrap()
    }

    fn claim(&self, role: &str, session: &str) -> Result<Value, LedgerError> {
        role_store::claim_with(
            self.root(),
            role,
            &self.identity(session),
            None,
            None,
            &self.ledger,
        )
    }

    fn assign(
        &self,
        role: &str,
        host: &str,
        session: &str,
        as_human: Option<&str>,
    ) -> Result<Value, LedgerError> {
        role_store::assign_with(
            self.root(),
            role,
            host,
            &self.identity(session),
            as_human,
            None,
            &self.ledger,
        )
    }

    fn who(&self) -> Value {
        role_store::who_with(self.root(), &self.ledger).unwrap()
    }
}

fn refused(error: LedgerError) -> (String, Value) {
    match error {
        LedgerError::Refused { code, detail, .. } => (code.to_string(), detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn message(error: LedgerError) -> String {
    match error {
        LedgerError::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

#[test]
fn claim_then_who_then_refusal_for_the_second_claimant() {
    let f = Fixture::new();
    let out = f.claim("dev", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    let lease = &out["lease"];
    assert_eq!(lease["role"], "dev");
    assert_eq!(lease["session"], "session-a");
    assert_eq!(lease["state"], "live");
    assert_eq!(lease["host"], cort::measure::host_name());
    assert_eq!(lease["model"], "glm-5.3");
    assert_eq!(lease["account"], "test-account");
    assert!(lease["claimed_at"]
        .as_str()
        .unwrap()
        .parse::<i128>()
        .is_ok());

    let who = f.who();
    assert_eq!(who["holders"].as_array().unwrap().len(), 1, "{who}");
    assert_eq!(who["holders"][0]["session"], "session-a");

    // A second session is refused with the holder, its host and its last seen, and nothing is
    // written for it.
    let before = f.events().len();
    let (code, detail) = refused(f.claim("dev", "session-b").unwrap_err());
    assert_eq!(code, "role_held");
    assert_eq!(detail["holder"], "session-a", "{detail}");
    assert_eq!(detail["holder_host"], cort::measure::host_name());
    assert_eq!(detail["state"], "live");
    assert!(detail["last_seen"]
        .as_str()
        .unwrap()
        .parse::<i128>()
        .is_ok());
    assert_eq!(f.events().len(), before);

    // The same session re-claiming its own role is not a refusal.
    let again = f.claim("dev", "session-a").unwrap();
    assert_eq!(again["outcome"], "claimed", "{again}");

    // A session that already holds a role may not claim a second one.
    let (code, detail) = refused(f.claim("ops", "session-a").unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert_eq!(detail["held"], "dev", "{detail}");
}

#[test]
fn claim_on_a_stale_lease_is_reported_as_a_takeover() {
    let f = Fixture::new();
    let stale_at = now_ns() - 45 * 60_000_000_000;
    f.insert_event(&json!({
        "id": "57a1e00000000001", "kind": "claim", "role": "dev",
        "session": "gone-session", "host": "old-host",
        "model": "older-model", "account": "old-account",
        "recorded_at": stale_at.to_string(),
    }));
    let out = f.claim("dev", "session-b").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    let takeover = &out["takeover"];
    assert_eq!(takeover["previous_holder"], "gone-session", "{out}");
    assert_eq!(takeover["host"], "old-host");
    assert_eq!(takeover["last_seen"], stale_at.to_string());
    assert_eq!(takeover["ended_with_sleep"], false);
    assert_eq!(out["lease"]["session"], "session-b");
    let who = f.who();
    assert_eq!(who["holders"][0]["session"], "session-b", "{who}");
    // The lean who line carries the ticket's eight fields, none empty.
    let lean = role_store::render_lean("who", &who);
    let lines: Vec<&str> = lean.lines().collect();
    assert_eq!(lines.len(), 1, "{lean}");
    let fields: Vec<&str> = lines[0].split('\t').collect();
    assert_eq!(fields.len(), 8, "{lean}");
    assert!(fields.iter().all(|field| !field.is_empty()), "{lean}");
    assert_eq!(fields[0], "dev");
    assert!(fields[1].starts_with("session-"), "{lean}");
    let claim_lean = role_store::render_lean("claim", &out);
    assert_eq!(
        claim_lean,
        format!("claimed dev takeover from {}\n", "gone-ses"),
        "{claim_lean}"
    );
}

#[test]
fn a_racing_claim_loses_writes_its_release_and_reports_role_held() {
    let f = Fixture::new();
    // The racing session's claim: written two seconds before this one claims, so it is the
    // earlier live claim and wins the fold.
    let earlier = now_ns() - 2_000_000_000;
    let race = json!({
        "id": "race0000000000001", "kind": "claim", "role": "dev",
        "session": "earlier-session", "host": "other-host",
        "recorded_at": earlier.to_string(),
    });
    let project = memory_store::project(f.root()).unwrap();
    // This session's claim is post 1 (the read), post 2 (the insert): the rival's claim lands
    // right after ours commits, before the re-read at post 3.
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: race,
        },
    );
    let (code, detail) = refused(f.claim("dev", "session-late").unwrap_err());
    assert_eq!(code, "role_held");
    assert_eq!(detail["holder"], "earlier-session", "{detail}");
    // The loser's own claim and its release both landed; the fold now answers the earlier
    // session, and `who` lists exactly that holder.
    assert_eq!(f.kinds(), ["claim", "claim", "release"], "{:?}", f.events());
    let release = &f.events()[2];
    assert_eq!(release["session"], "session-late");
    assert_eq!(release["why"], "lost_claim");
    let who = f.who();
    assert_eq!(who["holders"].as_array().unwrap().len(), 1, "{who}");
    assert_eq!(who["holders"][0]["session"], "earlier-session");
}

#[test]
fn placement_authority_is_the_live_coordinator_lease_or_a_human() {
    let f = Fixture::new();
    // A session with no coordinator lease is refused.
    let (code, _) = refused(f.assign("dev", "nuc", "plain", None).unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert!(f.events().is_empty());

    // The live coordinator lease holder may assign and unassign.
    f.claim("coordinator", "boss").unwrap();
    let out = f.assign("dev", "nuc", "boss", None).unwrap();
    assert_eq!(out["outcome"], "assigned", "{out}");
    let after = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    let dev = after["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "dev")
        .unwrap();
    assert_eq!(dev["assigned_hosts"], json!(["nuc"]), "{after}");
    let out = role_store::unassign_with(
        f.root(),
        "dev",
        "nuc",
        &f.identity("boss"),
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out["outcome"], "unassigned", "{out}");

    // `--as human` is recorded on the event, not verified.
    let out = f.assign("dev", "think", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "assigned", "{out}");
    let event = &f.events()[3];
    assert_eq!(event["kind"], "assign");
    assert_eq!(event["as"], "human");
    assert_eq!(event["session"], "plain");

    // A stale coordinator lease carries no authority: on a fresh component the only coordinator
    // claim is stale, and its session is still refused.
    let stale = Fixture::with_origin("roles-stale-coordinator");
    let stale_at = now_ns() - 45 * 60_000_000_000;
    stale.insert_event(&json!({
        "id": "c0a1000000000001", "kind": "claim", "role": "coordinator",
        "session": "sleepy-boss", "host": "nuc",
        "recorded_at": stale_at.to_string(),
    }));
    let (code, _) = refused(stale.assign("ops", "mac", "sleepy-boss", None).unwrap_err());
    assert_eq!(code, "role_not_permitted");
}

#[test]
fn release_rules_for_own_and_foreign_leases() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    // Releasing a lease nobody holds is refused.
    let (code, _) = refused(
        role_store::release_with(
            f.root(),
            "ops",
            &f.identity("session-a"),
            None,
            None,
            None,
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_held");
    // A session without authority cannot release another session's lease.
    f.claim("web", "session-b").unwrap();
    let (code, _) = refused(
        role_store::release_with(
            f.root(),
            "dev",
            &f.identity("session-b"),
            Some("session-a"),
            None,
            None,
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    // The coordinator can, and the event names both the holder and the actor.
    f.claim("coordinator", "boss").unwrap();
    let out = role_store::release_with(
        f.root(),
        "dev",
        &f.identity("boss"),
        Some("session-a"),
        Some("superseded".into()),
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out["outcome"], "released", "{out}");
    let release = f
        .events()
        .iter()
        .find(|e| e["kind"] == "release")
        .unwrap()
        .clone();
    assert_eq!(release["session"], "session-a");
    assert_eq!(release["by"], "boss");
    assert_eq!(release["why"], "superseded");
    // A released lease holds nobody.
    let who = f.who();
    let sessions: Vec<&str> = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["session"].as_str().unwrap())
        .collect();
    assert_eq!(sessions, ["boss", "session-b"], "{who}");
    // The holder releases its own lease without any authority.
    let out = role_store::release_with(
        f.root(),
        "web",
        &f.identity("session-b"),
        None,
        Some("sleep".into()),
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out["outcome"], "released", "{out}");
    assert_eq!(out["event_why"], "sleep");
}

#[test]
fn define_show_and_drift_roundtrip() {
    let f = Fixture::new();
    let args = cort::role::DefineArgs {
        role: "coordinator".into(),
        duties: Some("run the fleet".into()),
        may: Some("reassign roles".into()),
        answers_to: Some("human".into()),
        model: Some("glm-5.3".into()),
        account: Some("test-account".into()),
        stale_after: Some(15),
        priority: Some(7),
        ..Default::default()
    };
    let out =
        role_store::define_with(f.root(), args, Some("claude-code".into()), &f.ledger).unwrap();
    assert_eq!(out["outcome"], "defined", "{out}");
    assert_eq!(out["definition"]["duties"], "run the fleet");
    assert_eq!(out["definition"]["stale_after"], 15);
    assert_eq!(out["definition"]["priority"], 7);
    let lean = role_store::render_lean("define", &out);
    assert_eq!(lean, "defined coordinator\n", "{lean}");

    let show = role_store::show_with(f.root(), Some("coordinator"), &f.ledger).unwrap();
    let card = &show["role"];
    assert_eq!(card["duties"], "run the fleet", "{show}");
    assert_eq!(card["answers_to"], "human");
    assert_eq!(card["stale_after"], 15);
    assert_eq!(card["priority"], 7);
    assert_eq!(card["assigned_hosts"], json!([]));
    assert!(card.get("lease").is_none(), "{show}");
    // The lean card is key/value lines with no empty field.
    let lean = role_store::render_lean("show", &show);
    for line in lean.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 2, "{lean}");
        assert!(fields.iter().all(|field| !field.is_empty()), "{lean}");
    }
    assert!(lean.contains("stale_after\t15\n"), "{lean}");
    assert!(lean.contains("priority\t7\n"), "{lean}");
    assert!(lean.contains("duties\trun the fleet\n"), "{lean}");
    assert!(lean.contains("model\tglm-5.3\n"), "{lean}");

    // A claim and a placement join the cast list.
    f.claim("coordinator", "boss").unwrap();
    f.assign("dev", "nuc", "boss", None).unwrap();
    let list = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    assert_eq!(list["roles"].as_array().unwrap().len(), 2, "{list}");
    assert_eq!(list["roles"][0]["lease"]["session"], "boss");
    assert_eq!(
        list["placements"],
        json!([{"role": "dev", "host": "nuc"}]),
        "{list}"
    );

    // A lease drifts against the role's profile only where the profile names a field: dev has
    // no card, so a differing model there is not drift.
    let drifted = Identity {
        model: Some("sonnet-9".into()),
        ..f.identity("session-z")
    };
    role_store::claim_with(f.root(), "dev", &drifted, None, None, &f.ledger).unwrap();
    let who = f.who();
    let dev = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["role"] == "dev")
        .unwrap();
    assert!(dev.get("drift").is_none(), "dev has no profile: {who}");
    // The coordinator lease matches its profile exactly: no drift there either.
    let coordinator = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["role"] == "coordinator")
        .unwrap();
    assert!(coordinator.get("drift").is_none(), "{who}");
}

#[test]
fn drift_is_reported_where_the_profile_names_a_field() {
    let f = Fixture::new();
    role_store::define_with(
        f.root(),
        cort::role::DefineArgs {
            role: "dev".into(),
            model: Some("glm-5.3".into()),
            ..Default::default()
        },
        None,
        &f.ledger,
    )
    .unwrap();
    let drifted = Identity {
        model: Some("sonnet-9".into()),
        ..f.identity("session-z")
    };
    let out = role_store::claim_with(f.root(), "dev", &drifted, None, None, &f.ledger).unwrap();
    assert_eq!(out["lease"]["drift"], json!(["model"]), "{out}");
    let who = f.who();
    assert_eq!(who["holders"][0]["drift"], json!(["model"]), "{who}");
    let lean = role_store::render_lean("who", &who);
    assert!(lean.contains("\tsonnet-9\ttest-account\tlive\t"), "{lean}");
    assert!(lean.trim_end().ends_with("\tmodel"), "{lean}");
}

#[test]
fn renew_writes_one_event_per_live_role_and_noops_without_one() {
    let f = Fixture::new();
    let identity = f.identity("session-a");
    let out = role_store::renew_with(f.root(), &identity, None, &f.ledger).unwrap();
    assert_eq!(out["outcome"], "noop", "{out}");
    assert_eq!(f.events().len(), 0);

    f.claim("dev", "session-a").unwrap();
    let out = role_store::renew_with(f.root(), &identity, None, &f.ledger).unwrap();
    assert_eq!(out["outcome"], "renewed", "{out}");
    assert_eq!(out["roles"], json!(["dev"]));
    assert_eq!(f.kinds(), ["claim", "renew"]);
    let renew = &f.events()[1];
    assert_eq!(renew["session"], "session-a");
    assert_eq!(renew["account"], "test-account");
    // The fold reads the renew back as last_seen.
    let lease = &f.who()["holders"][0];
    assert_eq!(lease["last_seen"], renew["recorded_at"], "{lease}");
    assert_eq!(role_store::render_lean("renew", &out), "renewed dev\n");
    assert_eq!(
        role_store::render_lean("renew", &json!({"outcome": "noop"})),
        "noop\n"
    );

    // Another session's renew is a no-op for it.
    let out = role_store::renew_with(f.root(), &f.identity("session-b"), None, &f.ledger).unwrap();
    assert_eq!(out["outcome"], "noop", "{out}");
}

#[test]
fn renew_covers_this_sessions_own_stale_lease_but_never_a_taken_over_one() {
    let f = Fixture::new();
    let stale_at = now_ns() - 45 * 60_000_000_000;
    f.insert_event(&json!({
        "id": "57a2e00000000001", "kind": "claim", "role": "dev",
        "session": "session-a", "host": "old-host",
        "recorded_at": stale_at.to_string(),
    }));
    // Idle past stale-after with nobody taking over: still the holder, so the renew is written
    // and the lease is live again.
    let out = role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(out["outcome"], "renewed", "{out}");
    assert_eq!(out["roles"], json!(["dev"]), "{out}");
    let renew = f
        .events()
        .iter()
        .find(|e| e["kind"] == "renew")
        .unwrap()
        .clone();
    assert_eq!(renew["session"], "session-a");
    let lease = &f.who()["holders"][0];
    assert_eq!(lease["state"], "live", "{lease}");
    assert_eq!(lease["session"], "session-a");
    assert_eq!(lease["last_seen"], renew["recorded_at"], "{lease}");

    // A lease another session took over is never renewed by the old holder: web went stale,
    // session-b took it over, and session-a's renew touches only its own dev.
    f.insert_event(&json!({
        "id": "57a2e00000000002", "kind": "claim", "role": "web",
        "session": "session-a", "host": "old-host",
        "recorded_at": stale_at.to_string(),
    }));
    let takeover = f.claim("web", "session-b").unwrap();
    assert_eq!(takeover["outcome"], "claimed", "{takeover}");
    let out = role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(out["roles"], json!(["dev"]), "{out}");
    let out = role_store::renew_with(f.root(), &f.identity("session-b"), None, &f.ledger).unwrap();
    assert_eq!(out["roles"], json!(["web"]), "{out}");
}

#[test]
fn a_stale_leftover_does_not_block_a_second_claim() {
    let f = Fixture::new();
    let stale_at = now_ns() - 45 * 60_000_000_000;
    f.insert_event(&json!({
        "id": "57a2e00000000003", "kind": "claim", "role": "dev",
        "session": "session-a", "host": "old-host",
        "recorded_at": stale_at.to_string(),
    }));
    // The stale dev leftover does not block session-a from claiming ops.
    let out = f.claim("ops", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    assert_eq!(out["lease"]["role"], "ops");
    // A live lease on another role still does.
    let (code, detail) = refused(f.claim("web", "session-a").unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert_eq!(detail["held"], "ops", "{detail}");
}

#[test]
fn a_lost_insert_response_is_settled_by_reading_the_id_back() {
    let f = Fixture::new();
    // Post 1 reads the events, post 2 is the insert: forwarded (so it commits) and then the
    // answer is lost; the read-back finds the id and the claim reports success.
    f.arm(2, Action::ForwardThenTimeout);
    let out = f.claim("dev", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    assert_eq!(f.kinds(), ["claim"]);
    // Losing it without landing reports nothing was recorded.
    f.arm(2, Action::TimeoutOnly);
    let error = f.claim("ops", "session-b").unwrap_err();
    assert!(
        matches!(error, LedgerError::NotRecorded { .. }),
        "{error:?}"
    );
    assert_eq!(f.kinds(), ["claim"]);
}

#[test]
fn an_invalid_role_name_is_refused_before_any_network_round_trip() {
    let f = Fixture::new();
    let identity = f.identity("session-a");
    let posts = f.posts();
    for name in ["Bad_Name", "-lead", &"x".repeat(41)] {
        let error = role_store::define_with(
            f.root(),
            cort::role::DefineArgs {
                role: name.to_string(),
                ..Default::default()
            },
            None,
            &f.ledger,
        )
        .unwrap_err();
        assert!(message(error).starts_with("role_name_invalid"), "{name}");
        for result in [
            role_store::claim_with(f.root(), name, &identity, None, None, &f.ledger).map(drop),
            role_store::assign_with(f.root(), name, "nuc", &identity, None, None, &f.ledger)
                .map(drop),
            role_store::release_with(f.root(), name, &identity, None, None, None, None, &f.ledger)
                .map(drop),
            role_store::show_with(f.root(), Some(name), &f.ledger).map(drop),
        ] {
            assert!(result.is_err(), "{name}");
        }
    }
    assert_eq!(f.posts(), posts);
    assert!(f.events().is_empty());
}

#[test]
fn a_role_read_provisions_every_table_and_answers_empty() {
    let f = Fixture::with_origin("roles-fresh");
    // The fixture's constructor ran one `who` against a brand-new database: the whole schema
    // stands, and the answer was empty.
    let tables = f
        .query("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'project_%'")
        .unwrap()
        .len();
    assert_eq!(tables, 9);
    assert_eq!(f.who()["holders"], json!([]));
    let show = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    assert_eq!(show["roles"], json!([]), "{show}");
}

fn stale_claim(f: &Fixture, id: &str, role: &str, session: &str) {
    f.insert_event(&json!({
        "id": id, "kind": "claim", "role": role,
        "session": session, "host": "old-host",
        "recorded_at": (now_ns() - 45 * 60_000_000_000).to_string(),
    }));
}

#[test]
fn claiming_b_while_holding_stale_a_releases_a_first_and_a_renew_never_revives_it() {
    let f = Fixture::new();
    stale_claim(&f, "57a3e00000000001", "dev", "session-a");
    let out = f.claim("ops", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    assert_eq!(f.kinds(), ["claim", "release", "claim"], "{:?}", f.events());
    let release = f.events()[1].clone();
    assert_eq!(release["role"], "dev");
    assert_eq!(release["session"], "session-a");
    assert_eq!(release["why"], "superseded_by_claim");
    // The renew covers ops only: dev is released, not a second post.
    let renewed =
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(renewed["roles"], json!(["ops"]), "{renewed}");
    let who = f.who();
    let holders = who["holders"].as_array().unwrap();
    assert_eq!(holders.len(), 1, "{who}");
    assert_eq!(holders[0]["role"], "ops");
}

#[test]
fn a_live_second_role_is_refused_and_nothing_is_released_or_written() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    let before = f.events().len();
    let (code, _) = refused(f.claim("ops", "session-a").unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert_eq!(f.events().len(), before);
}

#[test]
fn a_concurrent_claim_of_the_same_sessions_other_role_sends_the_new_claim_back() {
    let f = Fixture::new();
    // The session's own claim of ops lands between this claim's read and its re-read.
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57a4e00000000001", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "other-terminal",
                "recorded_at": (now_ns() - 1_000_000).to_string(),
            }),
        },
    );
    let (code, detail) = refused(f.claim("dev", "session-a").unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert_eq!(detail["held"], "ops", "{detail}");
    let kinds = f.kinds();
    assert_eq!(kinds, ["claim", "claim", "release"], "{:?}", f.events());
    let release = &f.events()[2];
    assert_eq!(release["role"], "dev");
    assert_eq!(release["why"], "lost_claim");
    let who = f.who();
    assert_eq!(who["holders"].as_array().unwrap().len(), 1, "{who}");
    assert_eq!(who["holders"][0]["role"], "ops");
}

#[test]
fn unassign_needs_authority_and_leaves_the_placement_alone() {
    let f = Fixture::new();
    f.assign("dev", "nuc", "plain", Some("human")).unwrap();
    let before = f.events().len();
    let (code, _) = refused(
        role_store::unassign_with(
            f.root(),
            "dev",
            "nuc",
            &f.identity("plain"),
            None,
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    assert_eq!(f.events().len(), before);
    // Anything but the literal `human` is not authority either.
    let (code, _) = refused(
        role_store::unassign_with(
            f.root(),
            "dev",
            "nuc",
            &f.identity("plain"),
            Some("root"),
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    assert_eq!(f.events().len(), before);
}

#[test]
fn a_human_may_release_another_sessions_lease_and_it_is_recorded() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    let (code, _) = refused(
        role_store::release_with(
            f.root(),
            "dev",
            &f.identity("plain"),
            Some("session-a"),
            None,
            Some("root"),
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    let out = role_store::release_with(
        f.root(),
        "dev",
        &f.identity("plain"),
        Some("session-a"),
        Some("operator decision".into()),
        Some("human"),
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out["outcome"], "released", "{out}");
    let release = f.events().last().unwrap().clone();
    assert_eq!(release["session"], "session-a");
    assert_eq!(release["by"], "plain");
    assert_eq!(release["as"], "human");
    assert!(f.who()["holders"].as_array().unwrap().is_empty());
}

#[test]
fn a_loser_whose_release_cannot_be_written_is_told_its_claim_is_written() {
    let f = Fixture::new();
    let earlier = now_ns() - 2_000_000_000;
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "race0000000000002", "kind": "claim", "role": "dev",
                "session": "earlier-session", "host": "other-host",
                "recorded_at": earlier.to_string(),
            }),
        },
    );
    // Post 1 read, 2 insert (rival lands), 3 re-read, 4 the loser's release: lost, never landing.
    f.arm(4, Action::TimeoutOnly);
    let error = f.claim("dev", "session-late").unwrap_err();
    assert!(
        !matches!(error, LedgerError::NotRecorded { .. }),
        "the claim is in the table: {error:?}"
    );
    let text = message(error);
    let claim_id = f.events()[0]["id"].as_str().unwrap().to_string();
    assert!(text.contains(&claim_id), "{text}");
    assert!(
        text.contains("IS written, lost, and its release could not be written"),
        "{text}"
    );
    // `release` would refuse (the winner holds the role), so no command is offered.
    assert!(!text.contains("cort role release"), "{text}");
    assert!(text.contains("harmless"), "{text}");
    assert!(
        text.contains("never gives a claim against a live holder"),
        "{text}"
    );
    assert_eq!(f.kinds(), ["claim", "claim"], "{:?}", f.events());
}

#[test]
fn an_unreadable_answer_to_the_insert_is_outcome_unknown_and_the_claim_may_exist() {
    let f = Fixture::new();
    // Post 2 is the insert and post 3 the read-back: both lost, so nothing can be said.
    f.arm(2, Action::TimeoutOnly);
    f.arm(3, Action::TimeoutOnly);
    let error = f.claim("dev", "session-a").unwrap_err();
    assert!(
        matches!(error, LedgerError::OutcomeUnknown { .. }),
        "{error:?}"
    );
}

#[test]
fn a_failed_re_read_after_the_write_is_committed_unverified_and_keeps_its_message() {
    let f = Fixture::new();
    // A row this version cannot parse lands right after our insert: the re-read fails with that
    // row's own message, which must survive inside CommittedUnverified.
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({"id": "bad0000000000001", "kind": "claim", "role": "dev"}),
        },
    );
    match f.claim("dev", "session-a").unwrap_err() {
        LedgerError::CommittedUnverified { id, detail, .. } => {
            assert_eq!(id, f.events()[0]["id"].as_str().unwrap());
            let detail = detail.expect("the re-read's own message");
            assert!(detail.contains("invalid remote role row"), "{detail}");
            assert!(detail.contains("recorded_at"), "{detail}");
        }
        other => panic!("expected CommittedUnverified, got {other:?}"),
    }
    // A transport failure on the re-read carries its kind and no extra message.
    let g = Fixture::with_origin("roles-reread-timeout");
    g.arm(3, Action::TimeoutOnly);
    match g.claim("dev", "session-a").unwrap_err() {
        LedgerError::CommittedUnverified { detail, .. } => assert!(detail.is_none()),
        other => panic!("expected CommittedUnverified, got {other:?}"),
    }
}

#[test]
fn show_omits_a_released_lease_and_who_keeps_omitting_it() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    let live = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(live["role"]["lease"]["state"], "live", "{live}");
    role_store::release_with(
        f.root(),
        "dev",
        &f.identity("session-a"),
        None,
        Some("sleep".into()),
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    let one = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert!(one["role"].get("lease").is_none(), "{one}");
    let all = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    // `dev` has no card and no placement, so with its lease released it is not listed at all.
    assert_eq!(all["roles"], json!([]), "{all}");
    assert!(f.who()["holders"].as_array().unwrap().is_empty());
}

fn listed_roles(f: &Fixture) -> Vec<String> {
    role_store::show_with(f.root(), None, &f.ledger).unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["role"].as_str().unwrap().to_string())
        .collect()
}

fn release_own(f: &Fixture, role: &str, session: &str) {
    role_store::release_with(
        f.root(),
        role,
        &f.identity(session),
        None,
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
}

#[test]
fn an_undefined_role_with_a_released_lease_leaves_the_cast_list() {
    let f = Fixture::new();
    define_card(&f, "dev");
    f.claim("dev", "session-a").unwrap();
    release_own(&f, "dev", "session-a");
    undefine(&f, "dev", "plain", Some("human")).unwrap();
    assert_eq!(listed_roles(&f), Vec::<String>::new());
    // Asked by name, the role still answers.
    let one = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(one["role"]["role"], "dev", "{one}");
    assert_eq!(one["role"]["defined"], false, "{one}");
}

#[test]
fn a_never_defined_role_is_listed_only_while_its_lease_is_held() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    stale_claim(&f, "57a6e00000000001", "ops", "session-b");
    let who = f.who();
    assert_eq!(who["holders"][0]["state"], "live", "{who}");
    assert_eq!(who["holders"][1]["state"], "stale", "{who}");
    assert_eq!(listed_roles(&f), ["dev", "ops"]);

    release_own(&f, "dev", "session-a");
    assert_eq!(listed_roles(&f), ["ops"]);
    release_own(&f, "ops", "session-b");
    assert_eq!(listed_roles(&f), Vec::<String>::new());
}

#[test]
fn a_defined_role_with_a_released_lease_stays_in_the_cast_list() {
    let f = Fixture::new();
    define_card(&f, "dev");
    f.claim("dev", "session-a").unwrap();
    release_own(&f, "dev", "session-a");
    assert_eq!(listed_roles(&f), ["dev"]);
}

#[test]
fn takeover_then_the_new_holder_releases_leaves_the_role_free_in_the_store() {
    let f = Fixture::new();
    stale_claim(&f, "57a5e00000000001", "dev", "session-a");
    let out = f.claim("dev", "session-b").unwrap();
    assert_eq!(out["takeover"]["previous_holder"], "session-a", "{out}");
    role_store::release_with(
        f.root(),
        "dev",
        &f.identity("session-b"),
        None,
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    // The old holder is not resurrected: nobody holds dev, and its renew writes nothing.
    assert!(f.who()["holders"].as_array().unwrap().is_empty());
    let renewed =
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(renewed["outcome"], "noop", "{renewed}");
}

#[test]
fn alias_add_counts_role_rows_and_remove_refuses_to_split_a_role_or_session() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    use cort::role::DefineArgs;
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let define = |f: &Fixture, role: &str, duties: &str| {
        role_store::define_with(
            f.root(),
            DefineArgs {
                role: role.into(),
                duties: Some(duties.into()),
                ..Default::default()
            },
            None,
            &f.ledger,
        )
        .unwrap();
    };

    // An old project holding only role rows is accepted by `alias add`.
    let f = Fixture::new();
    define(&f, "dev", "build");
    f.query(&format!("UPDATE project_roles SET project = '{old}'"))
        .unwrap();
    let added = alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    assert_eq!(added.outcome, "linked");
    assert_eq!(
        role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap()["role"]["duties"],
        "build"
    );
    // All events of `dev` live on `old`, nothing on current: `alias remove` succeeds.
    alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();

    // Splitting one role (`define` on old, `claim` on current) is refused with `alias_in_use`.
    let f = Fixture::new();
    define(&f, "dev", "build");
    f.query(&format!("UPDATE project_roles SET project = '{old}'"))
        .unwrap();
    f.claim("dev", "session-a").unwrap();
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let err = message(
        alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err(),
    );
    assert!(err.starts_with("alias_in_use"), "{err}");
    assert!(err.contains("role dev"), "{err}");

    // Splitting one session across two roles (`claim dev` on old, `release` or `claim ops` on
    // current) is also refused with `alias_in_use`.
    let f = Fixture::new();
    stale_claim(&f, "57a5e00000000002", "dev", "session-s");
    f.query(&format!("UPDATE project_roles SET project = '{old}'"))
        .unwrap();
    f.claim("ops", "session-s").unwrap();
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let err = message(
        alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err(),
    );
    assert!(err.starts_with("alias_in_use"), "{err}");
    assert!(err.contains("role session session-s"), "{err}");

    // Disjoint roles and disjoint sessions separate cleanly.
    let f = Fixture::new();
    define(&f, "dev", "build");
    f.query(&format!("UPDATE project_roles SET project = '{old}'"))
        .unwrap();
    define(&f, "ops", "operate");
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
}

#[test]
fn a_claim_that_fails_after_the_stale_releases_says_what_was_written() {
    let f = Fixture::new();
    stale_claim(&f, "57a5e00000000001", "dev", "session-a");
    // Post 1 read, 2 the release of dev (lands), 3 the claim of ops: lost, never landing.
    f.arm(3, Action::TimeoutOnly);
    let text = message(f.claim("ops", "session-a").unwrap_err());
    assert!(text.contains("release of dev"), "{text}");
    assert!(text.contains("WAS written"), "{text}");
    assert!(text.contains("claim of ops"), "{text}");
    assert!(!text.contains("nothing was written"), "{text}");
    assert_eq!(f.kinds(), ["claim", "release"], "{:?}", f.events());
}

#[test]
fn a_stale_second_role_that_lands_during_a_claim_is_released_not_refreshed() {
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57a6e00000000001", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "old-host",
                "recorded_at": (now_ns() - 45 * 60_000_000_000).to_string(),
            }),
        },
    );
    let out = f.claim("dev", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    assert_eq!(f.kinds(), ["claim", "claim", "release"], "{:?}", f.events());
    let release = &f.events()[2];
    assert_eq!(release["role"], "ops");
    assert_eq!(release["session"], "session-a");
    assert_eq!(release["why"], "superseded_by_claim");
    let renewed =
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(renewed["roles"], json!(["dev"]), "{renewed}");
}

#[test]
fn a_self_reclaim_reports_no_takeover() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    let again = f.claim("dev", "session-a").unwrap();
    assert_eq!(again["outcome"], "claimed", "{again}");
    assert!(again.get("takeover").is_none(), "{again}");
    // Nor is re-claiming one's own stale lease.
    let g = Fixture::with_origin("roles-self-stale");
    stale_claim(&g, "57a7e00000000001", "dev", "session-a");
    let again = g.claim("dev", "session-a").unwrap();
    assert_eq!(again["outcome"], "claimed", "{again}");
    assert!(again.get("takeover").is_none(), "{again}");
}

fn stale_json(id: &str, role: &str, session: &str) -> Value {
    json!({
        "id": id, "kind": "claim", "role": role,
        "session": session, "host": "old-host",
        "recorded_at": (now_ns() - 45 * 60_000_000_000).to_string(),
    })
}

#[test]
fn a_claim_whose_write_fails_with_any_error_kind_still_names_the_pre_claim_release() {
    let f = Fixture::new();
    stale_claim(&f, "57a8e00000000001", "dev", "session-a");
    // Post 1 read, 2 the release of dev (lands), 3 the claim insert and 4 its read-back both
    // lost: OutcomeUnknown, not NotRecorded.
    f.arm(3, Action::TimeoutOnly);
    f.arm(4, Action::TimeoutOnly);
    let text = message(f.claim("ops", "session-a").unwrap_err());
    assert!(text.contains("release of dev"), "{text}");
    assert!(text.contains("WAS written"), "{text}");
    assert!(text.contains("claim of ops"), "{text}");
    assert!(text.contains("OutcomeUnknown"), "{text}");
}

#[test]
fn role_held_after_a_pre_claim_release_names_the_release_and_keeps_its_code() {
    let f = Fixture::new();
    stale_claim(&f, "57a9e00000000001", "old", "session-late");
    let project = memory_store::project(f.root()).unwrap();
    // Post 1 read, 2 the release of old, 3 the claim insert (an earlier rival lands), 4 re-read.
    f.arm(
        3,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57a9e00000000002", "kind": "claim", "role": "dev",
                "session": "earlier-session", "host": "other-host",
                "recorded_at": (now_ns() - 2_000_000_000).to_string(),
            }),
        },
    );
    match f.claim("dev", "session-late").unwrap_err() {
        LedgerError::Refused { code, message, .. } => {
            assert_eq!(code, "role_held");
            assert!(message.contains("release of old"), "{message}");
            assert!(message.contains("WAS written"), "{message}");
        }
        other => panic!("expected role_held, got {other:?}"),
    }
}

#[test]
fn second_role_refusal_after_a_pre_claim_release_names_the_release() {
    let f = Fixture::new();
    stale_claim(&f, "57aae00000000001", "old", "session-a");
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        3,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57aae00000000002", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "other-terminal",
                "recorded_at": (now_ns() - 1_000_000).to_string(),
            }),
        },
    );
    match f.claim("dev", "session-a").unwrap_err() {
        LedgerError::Refused { code, message, .. } => {
            assert_eq!(code, "role_not_permitted");
            assert!(message.contains("release of old"), "{message}");
        }
        other => panic!("expected role_not_permitted, got {other:?}"),
    }
}

#[test]
fn the_post_claim_loop_names_earlier_releases_the_pre_claim_ones_and_the_failed_one() {
    let f = Fixture::new();
    stale_claim(&f, "57abe00000000001", "old", "session-a");
    let project = memory_store::project(f.root()).unwrap();
    // Post 1 read, 2 release of old, 3 claim insert (two stale second roles land), 4 re-read,
    // 5 the first stale release (lands), 6 the second: lost.
    f.arm(
        3,
        Action::ForwardThenInjectMany {
            project,
            events: vec![
                stale_json("57abe00000000002", "ops", "session-a"),
                stale_json("57abe00000000003", "web", "session-a"),
            ],
        },
    );
    f.arm(6, Action::TimeoutOnly);
    let text = message(f.claim("dev", "session-a").unwrap_err());
    let released: Vec<String> = f
        .events()
        .iter()
        .filter(|e| e["kind"] == "release" && e["why"] == "superseded_by_claim")
        .map(|e| e["role"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(released.len(), 2, "old plus one loop release: {released:?}");
    let first = released.iter().find(|r| *r != "old").unwrap();
    let failed = if first == "ops" { "web" } else { "ops" };
    assert!(
        text.contains(&format!("release of stale {failed} was not")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "release of stale {first} (superseded_by_claim) WAS written"
        )),
        "{text}"
    );
    assert!(text.contains("release of old"), "{text}");
    assert!(text.contains("claim of dev WAS written"), "{text}");
}

#[test]
fn an_unknown_release_outcome_in_the_post_claim_loop_never_says_not_written() {
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    // Post 1 read, 2 claim insert (a stale second role lands), 3 re-read, 4 the stale release
    // insert and 5 its read-back both lost: it may have landed.
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: stale_json("57ace00000000001", "ops", "session-a"),
        },
    );
    f.arm(4, Action::TimeoutOnly);
    f.arm(5, Action::TimeoutOnly);
    let text = message(f.claim("dev", "session-a").unwrap_err());
    assert!(text.contains("claim of dev WAS written"), "{text}");
    assert!(text.contains("may or may not have been written"), "{text}");
    assert!(text.contains("outcome unknown"), "{text}");
    assert!(text.contains("cort role who"), "{text}");
    assert!(!text.contains("cort role release"), "{text}");
    assert!(!text.contains("was not"), "{text}");
}

#[test]
fn an_unknown_lost_claim_release_outcome_says_who_not_release_and_not_unwritten() {
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    // The session's own live claim of ops lands between read and re-read; the withdrawal of the
    // new dev claim (post 4 insert, 5 read-back) is lost both ways.
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57acf00000000001", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "other-terminal",
                "recorded_at": (now_ns() - 1_000_000).to_string(),
            }),
        },
    );
    f.arm(4, Action::TimeoutOnly);
    f.arm(5, Action::TimeoutOnly);
    let text = message(f.claim("dev", "session-a").unwrap_err());
    assert!(text.contains("IS written"), "{text}");
    assert!(text.contains("may or may not have been written"), "{text}");
    assert!(text.contains("cort role who"), "{text}");
    assert!(!text.contains("cort role release"), "{text}");
    assert!(!text.contains("was not written"), "{text}");
}

#[test]
fn a_withdrawn_claim_keeps_its_refusal_code_and_names_the_claim_and_its_release() {
    // role_held path
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57ad000000000001", "kind": "claim", "role": "dev",
                "session": "earlier-session", "host": "other-host",
                "recorded_at": (now_ns() - 2_000_000_000).to_string(),
            }),
        },
    );
    match f.claim("dev", "session-late").unwrap_err() {
        LedgerError::Refused { code, message, .. } => {
            assert_eq!(code, "role_held");
            let id = f.events()[0]["id"].as_str().unwrap().to_string();
            assert!(
                message.contains(&format!(
                    "claim event {id} and its lost_claim release were written; this session holds nothing new"
                )),
                "{message}"
            );
        }
        other => panic!("expected role_held, got {other:?}"),
    }
    // second_role_refusal path
    let g = Fixture::with_origin("roles-withdrawn-second");
    let project = memory_store::project(g.root()).unwrap();
    g.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57ad000000000002", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "other-terminal",
                "recorded_at": (now_ns() - 1_000_000).to_string(),
            }),
        },
    );
    match g.claim("dev", "session-a").unwrap_err() {
        LedgerError::Refused { code, message, .. } => {
            assert_eq!(code, "role_not_permitted");
            let id = g.events()[0]["id"].as_str().unwrap().to_string();
            assert!(
                message.contains(&format!(
                    "claim event {id} and its lost_claim release were written; this session holds nothing new"
                )),
                "{message}"
            );
        }
        other => panic!("expected role_not_permitted, got {other:?}"),
    }
}

#[test]
fn with_no_lease_after_the_re_read_a_failed_withdrawal_offers_who_not_release() {
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    // The re-read shows the claim already released (a release for this session lands after it),
    // so no one holds dev and `release` would answer role_not_held. The withdrawal (post 4) is lost.
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57ae000000000001", "kind": "release", "role": "dev",
                "session": "session-a", "why": "elsewhere",
                "recorded_at": (now_ns() + 60_000_000_000).to_string(),
            }),
        },
    );
    f.arm(4, Action::TimeoutOnly);
    let text = message(f.claim("dev", "session-a").unwrap_err());
    assert!(text.contains("IS written"), "{text}");
    assert!(text.contains("cort role who"), "{text}");
    assert!(!text.contains("cort role release"), "{text}");
}

#[test]
fn a_loser_whose_release_outcome_is_unknown_is_never_told_it_was_not_written() {
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "race0000000000003", "kind": "claim", "role": "dev",
                "session": "earlier-session", "host": "other-host",
                "recorded_at": (now_ns() - 2_000_000_000).to_string(),
            }),
        },
    );
    // Post 4 the loser's release insert, 5 its read-back: both lost, so the outcome is unknown.
    f.arm(4, Action::TimeoutOnly);
    f.arm(5, Action::TimeoutOnly);
    let text = message(f.claim("dev", "session-late").unwrap_err());
    assert!(text.contains("IS written, lost"), "{text}");
    assert!(text.contains("may or may not have been written"), "{text}");
    assert!(text.contains("harmless either way"), "{text}");
    assert!(!text.contains("could not be written"), "{text}");
    assert!(!text.contains("cort role release"), "{text}");
}

fn define_card(f: &Fixture, role: &str) -> Value {
    let args = cort::role::DefineArgs {
        role: role.into(),
        duties: Some("a card".into()),
        ..Default::default()
    };
    role_store::define_with(f.root(), args, None, &f.ledger).unwrap()
}

fn undefine(
    f: &Fixture,
    role: &str,
    session: &str,
    as_human: Option<&str>,
) -> Result<Value, LedgerError> {
    role_store::undefine_with(
        f.root(),
        role,
        &f.identity(session),
        as_human,
        None,
        &f.ledger,
    )
}

fn refused_full(error: LedgerError) -> (String, String, Value) {
    match error {
        LedgerError::Refused {
            code,
            message,
            detail,
        } => (code.to_string(), message, detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn undefine_removes_a_bare_card_and_a_later_define_starts_afresh() {
    let f = Fixture::new();
    define_card(&f, "dev");
    let out = undefine(&f, "dev", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "undefined", "{out}");
    assert_eq!(out["role"], "dev");
    let id = out["event"].as_str().unwrap();
    let event = f.events().into_iter().find(|e| e["id"] == id).unwrap();
    assert_eq!(event["kind"], "undefine");
    assert_eq!(event["as"], "human");
    let shown = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(shown["role"]["defined"], false, "{shown}");
    // Authority is assign's: the live coordinator lease works too.
    define_card(&f, "ops");
    f.claim("coordinator", "boss").unwrap();
    assert_eq!(
        undefine(&f, "ops", "boss", None).unwrap()["outcome"],
        "undefined"
    );
}

#[test]
fn undefine_is_refused_with_every_blocker_listed_and_writes_nothing() {
    // One host.
    let f = Fixture::new();
    define_card(&f, "dev");
    f.assign("dev", "nuc", "p", Some("human")).unwrap();
    let before = f.events().len();
    let (code, message, detail) =
        refused_full(undefine(&f, "dev", "p", Some("human")).unwrap_err());
    assert_eq!(code, "role_undefine_blocked");
    assert!(message.contains("nuc"), "{message}");
    assert_eq!(detail["assigned_hosts"], json!(["nuc"]));
    assert!(detail["holder"].is_null(), "{detail}");
    assert_eq!(f.events().len(), before);

    // Two hosts.
    f.assign("dev", "think", "p", Some("human")).unwrap();
    let before = f.events().len();
    let (_, message, detail) = refused_full(undefine(&f, "dev", "p", Some("human")).unwrap_err());
    assert!(
        message.contains("nuc") && message.contains("think"),
        "{message}"
    );
    assert_eq!(detail["assigned_hosts"], json!(["nuc", "think"]));
    assert_eq!(f.events().len(), before);

    // A live holder.
    let f = Fixture::new();
    define_card(&f, "dev");
    f.claim("dev", "holder-a").unwrap();
    let before = f.events().len();
    let (code, message, detail) =
        refused_full(undefine(&f, "dev", "p", Some("human")).unwrap_err());
    assert_eq!(code, "role_undefine_blocked");
    assert!(
        message.contains("holder-a") && message.contains("live"),
        "{message}"
    );
    assert_eq!(
        detail["holder"],
        json!({"session": "holder-a", "state": "live"})
    );
    assert_eq!(detail["assigned_hosts"], json!([]));
    assert_eq!(f.events().len(), before);

    // A stale holder.
    let f = Fixture::new();
    define_card(&f, "dev");
    let stale_at = now_ns() - 45 * 60_000_000_000;
    f.insert_event(&json!({
        "id": "c0a1000000000002", "kind": "claim", "role": "dev",
        "session": "sleepy", "host": "nuc", "recorded_at": stale_at.to_string(),
    }));
    let before = f.events().len();
    let (_, message, detail) = refused_full(undefine(&f, "dev", "p", Some("human")).unwrap_err());
    assert!(
        message.contains("sleepy") && message.contains("stale"),
        "{message}"
    );
    assert_eq!(
        detail["holder"],
        json!({"session": "sleepy", "state": "stale"})
    );
    assert_eq!(f.events().len(), before);

    // Host and holder together: both are listed, and once both are cleared it succeeds.
    let f = Fixture::new();
    define_card(&f, "dev");
    f.assign("dev", "nuc", "p", Some("human")).unwrap();
    f.claim("dev", "holder-a").unwrap();
    let before = f.events().len();
    let (_, message, detail) = refused_full(undefine(&f, "dev", "p", Some("human")).unwrap_err());
    assert!(
        message.contains("nuc") && message.contains("holder-a"),
        "{message}"
    );
    assert_eq!(detail["assigned_hosts"], json!(["nuc"]));
    assert_eq!(detail["holder"]["session"], "holder-a");
    assert_eq!(f.events().len(), before);
    role_store::unassign_with(
        f.root(),
        "dev",
        "nuc",
        &f.identity("p"),
        Some("human"),
        None,
        &f.ledger,
    )
    .unwrap();
    role_store::release_with(
        f.root(),
        "dev",
        &f.identity("holder-a"),
        None,
        None,
        None,
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(
        undefine(&f, "dev", "p", Some("human")).unwrap()["outcome"],
        "undefined"
    );
}

#[test]
fn undefine_without_authority_or_for_an_undefined_role_is_refused_and_writes_nothing() {
    let f = Fixture::new();
    define_card(&f, "dev");
    let before = f.events().len();
    let (code, _) = refused(undefine(&f, "dev", "plain", None).unwrap_err());
    assert_eq!(code, "role_not_permitted");
    let (code, _) = refused(undefine(&f, "dev", "plain", Some("root")).unwrap_err());
    assert_eq!(code, "role_not_permitted");
    assert_eq!(f.events().len(), before);
    let (code, _) = refused(undefine(&f, "ghost", "plain", Some("human")).unwrap_err());
    assert_eq!(code, "role_not_defined");
    assert_eq!(f.events().len(), before);
}

#[test]
fn define_hints_only_for_a_name_that_contains_but_is_not_coordinator() {
    let f = Fixture::new();
    for (name, hint) in [
        ("bsr-coordinator", true),
        ("coordinator", false),
        ("reviewer", false),
    ] {
        let out = define_card(&f, name);
        assert_eq!(out["outcome"], "defined", "{out}");
        assert_eq!(out.get("hint").is_some(), hint, "{name}: {out}");
        if hint {
            let text = out["hint"].as_str().unwrap();
            assert!(text.contains("exactly `coordinator`"), "{text}");
        }
    }
}

#[test]
fn a_claim_whose_request_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    let before = f.posts();
    // Post 2 is the insert (post 1 the read); a read-back would be post 3.
    f.arm(2, Action::NeverSent);
    let error = f.claim("dev", "session-a").unwrap_err();
    assert!(
        matches!(error, LedgerError::NotRecorded { .. }),
        "{error:?}"
    );
    assert_eq!(f.posts(), before + 2);
    assert!(f.kinds().is_empty());
}

#[test]
fn a_claim_that_may_have_been_sent_still_reads_back() {
    let f = Fixture::new();
    let before = f.posts();
    f.arm(2, Action::TimeoutOnly);
    let error = f.claim("dev", "session-a").unwrap_err();
    assert!(
        matches!(error, LedgerError::NotRecorded { .. }),
        "{error:?}"
    );
    assert_eq!(f.posts(), before + 3);
}

// #19 t1: `--as agent-proposal` at the store (§2 guards, §13.1-§13.4).

const AP: &str = cort::role::AGENT_PROPOSAL;

fn define_as(f: &Fixture, role: &str, as_human: Option<&str>) -> Result<Value, LedgerError> {
    role_store::define_with(
        f.root(),
        cort::role::DefineArgs {
            role: role.into(),
            as_human: as_human.map(str::to_string),
            ..Default::default()
        },
        None,
        &f.ledger,
    )
}

fn claim_as(
    f: &Fixture,
    role: &str,
    session: &str,
    as_human: Option<&str>,
) -> Result<Value, LedgerError> {
    role_store::claim_with(
        f.root(),
        role,
        &f.identity(session),
        as_human,
        None,
        &f.ledger,
    )
}

fn assign_as(
    f: &Fixture,
    role: &str,
    host: &str,
    session: &str,
    as_human: Option<&str>,
) -> Result<Value, LedgerError> {
    f.assign(role, host, session, as_human)
}

fn own_host(f: &Fixture) -> String {
    f.identity("probe").host
}

/// One raw claim, `age_ns` old, as another machine wrote it.
fn raw_claim(f: &Fixture, id: &str, role: &str, session: &str, host: &str, age_ns: i128) {
    f.insert_event(&json!({
        "id": id, "kind": "claim", "role": role, "session": session, "host": host,
        "model": "other-model", "account": "other-account",
        "recorded_at": (now_ns() - age_ns).to_string(),
    }));
}

#[test]
fn an_agent_proposal_define_records_provenance_and_refuses_a_standing_card() {
    let f = Fixture::new();
    let out = define_as(&f, "dev", Some(AP)).unwrap();
    assert_eq!(out["outcome"], "defined", "{out}");
    assert_eq!(f.events()[0]["as"], AP, "{:?}", f.events());
    let show = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(show["role"]["as"], AP, "{show}");
    assert_eq!(show["role"]["assigned_hosts"], json!([]));
    let lean = role_store::render_lean("show", &show);
    assert!(lean.contains("role\tdev (agent proposal)\n"), "{lean}");
    // The card stands now: a second agent define is refused before writing (§13.4).
    let (code, detail) = refused(define_as(&f, "dev", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(f.kinds(), ["define"], "{:?}", f.events());
    // And over a human's card the same refusal leaves the human's definition standing.
    let g = Fixture::with_origin("roles-agent-define-human");
    let mut human = cort::role::DefineArgs {
        role: "dev".into(),
        duties: Some("the human card".into()),
        ..Default::default()
    };
    human.as_human = Some("human".into());
    role_store::define_with(g.root(), human, None, &g.ledger).unwrap();
    let (code, _) = refused(define_as(&g, "dev", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused");
    assert_eq!(g.kinds(), ["define"], "{:?}", g.events());
    let show = role_store::show_with(g.root(), Some("dev"), &g.ledger).unwrap();
    assert_eq!(show["role"]["duties"], "the human card", "{show}");
    assert!(show["role"].get("as").is_none(), "{show}");
}

#[test]
fn an_agent_proposal_claim_refuses_holders_and_foreign_placements_before_writing() {
    // A live holder: refused by name, nothing written.
    let f = Fixture::new();
    f.claim("dev", "holder").unwrap();
    let (code, detail) = refused(claim_as(&f, "dev", "s2", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["holder"], "holder");
    assert_eq!(detail["state"], "live");
    assert_eq!(f.kinds(), ["claim"], "{:?}", f.events());
    // A stale holder is never taken over by a proposal either.
    let g = Fixture::with_origin("roles-agent-claim-stale");
    raw_claim(
        &g,
        "staleclaim000001",
        "dev",
        "old-s",
        "old-host",
        60 * 60_000_000_000,
    );
    let (code, detail) = refused(claim_as(&g, "dev", "s2", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["holder"], "old-s");
    assert_eq!(detail["state"], "stale");
    assert_eq!(g.kinds(), ["claim"], "{:?}", g.events());
    // A placement on another host refuses the claim before any write (§13.2).
    let h = Fixture::with_origin("roles-agent-claim-foreign");
    h.assign("dev", "other-host", "human", Some("human"))
        .unwrap();
    let (code, detail) = refused(claim_as(&h, "dev", "s2", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["blocking_hosts"], json!(["other-host"]));
    assert_eq!(h.kinds(), ["assign"], "{:?}", h.events());
    // Nobody holds it and nothing carries it elsewhere: the claim lands, marked — and `who`
    // is unchanged by provenance (§13.3): no holder `as`, no placements field.
    let k = Fixture::with_origin("roles-agent-claim-ok");
    claim_as(&k, "dev", "s1", Some(AP)).unwrap();
    assert_eq!(k.events()[0]["as"], AP, "{:?}", k.events());
    let who = k.who();
    assert_eq!(who["holders"][0]["session"], "s1", "{who}");
    assert!(who["holders"][0].get("as").is_none(), "{who}");
    assert!(who.get("placements").is_none(), "{who}");
    // The same session re-claiming as a proposal is its own lease, not a takeover.
    claim_as(&k, "dev", "s1", Some(AP)).unwrap();
}

#[test]
fn an_agent_proposal_claim_that_loses_the_race_is_withdrawn_and_refused() {
    let f = Fixture::new();
    // The rival proposal: written two seconds before ours, so it is the earlier claim and
    // wins the fold; ours lands after its read, between the insert and the re-read.
    let race = json!({
        "id": "race0000000000009", "kind": "claim", "role": "dev",
        "session": "earlier-session", "host": "other-host", "as": AP,
        "recorded_at": (now_ns() - 2_000_000_000).to_string(),
    });
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: race,
        },
    );
    let (code, detail) = refused(claim_as(&f, "dev", "session-late", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["holder"], "earlier-session", "{detail}");
    // The loser's claim and its lost_claim release both landed (§13.2's settle).
    assert_eq!(f.kinds(), ["claim", "claim", "release"], "{:?}", f.events());
    let release = &f.events()[2];
    assert_eq!(release["session"], "session-late");
    assert_eq!(release["why"], "lost_claim");
    let who = f.who();
    assert_eq!(who["holders"][0]["session"], "earlier-session", "{who}");
}

#[test]
fn an_agent_proposal_assign_needs_the_live_lease_the_own_host_and_no_foreign_placement() {
    // Happy path — through §2's checks, never `authority()`: `s1` holds no coordinator
    // lease and did not act as human, yet the assign lands.
    let f = Fixture::new();
    let host = own_host(&f);
    claim_as(&f, "dev", "s1", Some(AP)).unwrap();
    let out = assign_as(&f, "dev", &host, "s1", Some(AP)).unwrap();
    assert_eq!(out["outcome"], "assigned", "{out}");
    assert_eq!(f.events()[1]["as"], AP, "{:?}", f.events());
    let show = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    let dev = show["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "dev")
        .unwrap();
    // `assigned_hosts` stays the pinned string array; provenance rides the placements entry.
    assert_eq!(dev["assigned_hosts"], json!([host.clone()]), "{show}");
    assert!(dev["assigned_hosts"][0].is_string());
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": host, "as": AP}]),
        "{show}"
    );
    let lean = role_store::render_lean("show", &show);
    assert!(
        lean.contains(&format!("dev\t{host} (agent proposal)\t")),
        "{lean}"
    );
    // No lease: refused, nothing written.
    let g = Fixture::with_origin("roles-agent-assign-nolease");
    let host = own_host(&g);
    let (code, detail) = refused(assign_as(&g, "dev", &host, "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["session"], "s1");
    assert!(g.kinds().is_empty(), "{:?}", g.events());
    // Another machine's host: refused before the lease is even consulted.
    let h = Fixture::with_origin("roles-agent-assign-foreign-target");
    let host = own_host(&h);
    claim_as(&h, "dev", "s1", Some(AP)).unwrap();
    let (code, detail) = refused(assign_as(&h, "dev", "other-host", "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["own_host"], host);
    assert_eq!(h.kinds(), ["claim"], "{:?}", h.events());
    // Another host already carries the role: refused by name.
    let k = Fixture::with_origin("roles-agent-assign-foreign-carrier");
    let host = own_host(&k);
    claim_as(&k, "dev", "s1", Some(AP)).unwrap();
    k.assign("dev", "other-host", "human", Some("human"))
        .unwrap();
    let (code, detail) = refused(assign_as(&k, "dev", &host, "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["blocking_hosts"], json!(["other-host"]));
    assert_eq!(k.kinds(), ["claim", "assign"], "{:?}", k.events());
    // A stale lease of one's own: refused as stale, not as a takeover.
    let m = Fixture::with_origin("roles-agent-assign-stale");
    let host = own_host(&m);
    raw_claim(
        &m,
        "staleclaim000002",
        "dev",
        "s1",
        &host,
        60 * 60_000_000_000,
    );
    let (code, detail) = refused(assign_as(&m, "dev", &host, "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["state"], "stale");
    // A released lease held by somebody else is no lease at all: the refusal names the
    // missing lease, not the released holder.
    let n = Fixture::with_origin("roles-agent-assign-released");
    let host = own_host(&n);
    raw_claim(
        &n,
        "staleclaim000003",
        "dev",
        "gone-s",
        "old-host",
        60 * 60_000_000_000,
    );
    n.insert_event(&json!({
        "id": "release000000001", "kind": "release", "role": "dev", "session": "gone-s",
        "why": "sleep",
        "recorded_at": (now_ns() - 50 * 60_000_000_000).to_string(),
    }));
    let (code, detail) = refused(assign_as(&n, "dev", &host, "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["session"], "s1", "{detail}");
    assert!(detail.get("holder").is_none(), "{detail}");
}

#[test]
fn an_agent_proposal_may_not_unassign_undefine_or_release_another_even_as_coordinator() {
    let f = Fixture::new();
    let host = own_host(&f);
    // `boss` holds the live coordinator lease, so `authority()` alone would allow all three
    // acts below; the agent-proposal refusal (§13.4) is what stops them.
    f.claim("coordinator", "boss").unwrap();
    f.assign("dev", &host, "boss", None).unwrap();
    claim_as(&f, "dev", "s1", Some(AP)).unwrap();
    f.claim("ops", "victim").unwrap();
    let boss = f.identity("boss");
    let (code, _) = refused(
        role_store::unassign_with(f.root(), "dev", &host, &boss, Some(AP), None, &f.ledger)
            .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    let (code, _) = refused(
        role_store::undefine_with(f.root(), "dev", &boss, Some(AP), None, &f.ledger).unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    let (code, _) = refused(
        role_store::release_with(
            f.root(),
            "ops",
            &boss,
            Some("victim"),
            None,
            Some(AP),
            None,
            &f.ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "role_not_permitted");
    // Nothing moved: the placement, the card and the victim's lease all stand.
    let show = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": host}]),
        "{show}"
    );
    assert!(f.who()["holders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["role"] == "ops" && h["session"] == "victim"));
    // Releasing one's own lease as a proposal is allowed, and recorded as such.
    let out = role_store::release_with(
        f.root(),
        "dev",
        &f.identity("s1"),
        None,
        None,
        Some(AP),
        None,
        &f.ledger,
    )
    .unwrap();
    assert_eq!(out["outcome"], "released", "{out}");
    let events = f.events();
    let release = events
        .iter()
        .find(|e| e["kind"] == "release" && e["role"] == "dev")
        .unwrap();
    assert_eq!(release["as"], AP, "{release}");
}

#[test]
fn a_racing_foreign_placement_makes_an_agent_assign_lose_without_a_placement() {
    let f = Fixture::new();
    claim_as(&f, "dev", "s1", Some(AP)).unwrap();
    let host = own_host(&f);
    // A foreign assign with an earlier instant lands right after ours commits: the fold
    // applies it first, so our proposal assign is ignored and the re-read says so (§13.1).
    let foreign = json!({
        "id": "assign00000000001", "kind": "assign", "role": "dev", "host": "other-host",
        "session": "boss",
        "recorded_at": (now_ns() - 1_000_000_000).to_string(),
    });
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: foreign,
        },
    );
    let (code, detail) = refused(assign_as(&f, "dev", &host, "s1", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    let show = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": "other-host"}]),
        "{show}: only the racing placement stands"
    );
    assert_eq!(f.kinds(), ["claim", "assign", "assign"], "{:?}", f.events());
}

#[test]
fn a_failed_re_read_after_an_agent_write_is_committed_unverified() {
    // Define: post 1 the pre-read, post 2 the insert, post 3 the re-read.
    let f = Fixture::new();
    f.arm(3, Action::TimeoutOnly);
    match define_as(&f, "dev", Some(AP)).unwrap_err() {
        LedgerError::CommittedUnverified { id, .. } => {
            assert_eq!(id, f.events()[0]["id"].as_str().unwrap());
        }
        other => panic!("expected CommittedUnverified, got {other:?}"),
    }
    assert_eq!(
        f.kinds(),
        ["define"],
        "the write itself landed: {:?}",
        f.events()
    );
    // Assign: same shape (read, insert, re-read).
    let g = Fixture::with_origin("roles-agent-assign-unverified");
    claim_as(&g, "dev", "s1", Some(AP)).unwrap();
    let host = own_host(&g);
    g.arm(3, Action::TimeoutOnly);
    match assign_as(&g, "dev", &host, "s1", Some(AP)).unwrap_err() {
        LedgerError::CommittedUnverified { id, .. } => {
            let events = g.events();
            let assign = events.iter().find(|e| e["kind"] == "assign").unwrap();
            assert_eq!(id, assign["id"].as_str().unwrap());
        }
        other => panic!("expected CommittedUnverified, got {other:?}"),
    }
}

#[test]
fn a_racing_human_define_wins_over_an_agent_define_at_the_store() {
    let f = Fixture::new();
    let human = json!({
        "id": "define00000000001", "kind": "define", "role": "dev", "duties": "the human card",
        "recorded_at": (now_ns() - 1_000_000_000).to_string(),
    });
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: human,
        },
    );
    let (code, _) = refused(define_as(&f, "dev", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused");
    let show = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(show["role"]["duties"], "the human card", "{show}");
    assert!(show["role"].get("as").is_none(), "{show}");
}

#[test]
fn later_human_events_clear_provenance_in_the_store_view() {
    let f = Fixture::new();
    let host = own_host(&f);
    define_as(&f, "dev", Some(AP)).unwrap();
    claim_as(&f, "dev", "s1", Some(AP)).unwrap();
    assign_as(&f, "dev", &host, "s1", Some(AP)).unwrap();
    // A human assign of the same host clears the placement's provenance (§13.3).
    f.assign("dev", &host, "human", Some("human")).unwrap();
    let show = role_store::show_with(f.root(), None, &f.ledger).unwrap();
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": host}]),
        "{show}"
    );
    // A human define replaces the card and clears the definition's provenance.
    let mut human = cort::role::DefineArgs {
        role: "dev".into(),
        duties: Some("the human card".into()),
        ..Default::default()
    };
    human.as_human = Some("human".into());
    role_store::define_with(f.root(), human, None, &f.ledger).unwrap();
    let show = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(show["role"]["duties"], "the human card", "{show}");
    assert!(show["role"].get("as").is_none(), "{show}");
}

#[test]
fn single_role_lean_assigned_line_marks_an_agent_proposal_host() {
    // #19 r2 (finding 2): the single-role lean `assigned` line carries ` (agent proposal)`
    // beside the host, like the list form; JSON keeps `assigned_hosts` a plain string array
    // and puts provenance on the top-level `placements` entries.
    let f = Fixture::new();
    let host = own_host(&f);
    claim_as(&f, "dev", "s1", Some(AP)).unwrap();
    assign_as(&f, "dev", &host, "s1", Some(AP)).unwrap();
    let show = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(
        show["role"]["assigned_hosts"],
        json!([host.clone()]),
        "{show}"
    );
    assert!(show["role"]["assigned_hosts"][0].is_string(), "{show}");
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": host, "as": AP}]),
        "{show}"
    );
    let lean = role_store::render_lean("show", &show);
    assert!(
        lean.contains(&format!("assigned\t{host} (agent proposal)\n")),
        "{lean}"
    );
    // A human placement on the single-role form is unmarked.
    let g = Fixture::with_origin("roles-single-lean-human");
    let host = own_host(&g);
    g.assign("dev", &host, "human", Some("human")).unwrap();
    let show = role_store::show_with(g.root(), Some("dev"), &g.ledger).unwrap();
    assert_eq!(
        show["placements"],
        json!([{"role": "dev", "host": host}]),
        "{show}"
    );
    let lean = role_store::render_lean("show", &show);
    assert!(lean.contains(&format!("assigned\t{host}\n")), "{lean}");
    assert!(!lean.contains("(agent proposal)"), "{lean}");
}

#[test]
fn an_agent_proposal_claim_while_holding_a_live_role_is_refused_before_writing() {
    // #19 r2 (finding 3): the pre-write second-role check under `--as agent-proposal` returns
    // `role_proposal_refused`, matching `settle_claim` — and, like the plain refusal, writes
    // nothing.
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    let before = f.kinds();
    let (code, detail) = refused(claim_as(&f, "ops", "session-a", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["held"], "dev", "{detail}");
    assert_eq!(detail["role"], "ops", "{detail}");
    assert_eq!(f.kinds(), before, "{:?}", f.events());
}

#[test]
fn an_agent_proposal_claim_that_races_a_second_live_role_is_withdrawn_and_refused() {
    // #19 r2 (finding 3): `settle_claim`'s branch — this session's own concurrent claim of
    // `ops` lands between the dev claim's read and re-read; the dev claim is withdrawn with a
    // `lost_claim` release and refused as a proposal, naming the held role.
    let f = Fixture::new();
    let project = memory_store::project(f.root()).unwrap();
    f.arm(
        2,
        Action::ForwardThenInject {
            project,
            event: json!({
                "id": "57a4e00000000002", "kind": "claim", "role": "ops",
                "session": "session-a", "host": "other-terminal", "as": AP,
                "recorded_at": (now_ns() - 1_000_000).to_string(),
            }),
        },
    );
    let (code, detail) = refused(claim_as(&f, "dev", "session-a", Some(AP)).unwrap_err());
    assert_eq!(code, "role_proposal_refused", "{detail}");
    assert_eq!(detail["held"], "ops", "{detail}");
    assert_eq!(detail["role"], "dev", "{detail}");
    // Withdrawn: the loser's dev claim and its lost_claim release both landed.
    assert_eq!(f.kinds(), ["claim", "claim", "release"], "{:?}", f.events());
    let release = &f.events()[2];
    assert_eq!(release["role"], "dev", "{release:?}");
    assert_eq!(release["session"], "session-a", "{release:?}");
    assert_eq!(release["why"], "lost_claim", "{release:?}");
    let who = f.who();
    let holders = who["holders"].as_array().unwrap();
    assert_eq!(holders.len(), 1, "{who}");
    assert_eq!(holders[0]["role"], "ops", "{who}");
}

#[test]
fn who_json_is_the_pinned_machine_contract_for_none_live_and_stale() {
    // #23: `cort role who -f json` prints this payload verbatim, so its shape is the stable
    // contract a program consumer (claudecat's coordinator) parses instead of the lean TSV.
    const MIN_NS: i128 = 60_000_000_000;
    let f = Fixture::new();

    // No holder anywhere: the pinned top level, an empty holders array.
    let who = f.who();
    let top: Vec<&String> = who.as_object().unwrap().keys().collect();
    assert_eq!(top, ["holders", "project_id"], "{who}");
    assert_eq!(who["holders"], json!([]), "{who}");

    // Live: every field cort knows, null where it does not (this claim carried no harness).
    f.claim("dev", "session-a").unwrap();
    let stale_at = now_ns() - 45 * MIN_NS;
    f.insert_event(&json!({
        "id": "57b1000000000001", "kind": "claim", "role": "ops",
        "session": "gone-session", "host": "old-host", "harness": "codex",
        "recorded_at": stale_at.to_string(),
    }));
    let who = f.who();
    let holders = who["holders"].as_array().unwrap();
    // Sorted by role name (the cast map's order), never database order.
    assert_eq!(
        holders
            .iter()
            .map(|h| h["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["dev", "ops"],
        "{who}"
    );
    let dev = &holders[0];
    let dev_keys: Vec<&String> = dev.as_object().unwrap().keys().collect();
    assert_eq!(
        dev_keys,
        [
            "account",
            "claimed_at",
            "ended_with_sleep",
            "expires_at",
            "harness",
            "host",
            "last_seen",
            "model",
            "role",
            "session",
            "state",
        ],
        "{dev}"
    );
    assert_eq!(dev["session"], "session-a");
    assert_eq!(dev["host"], cort::measure::host_name());
    assert_eq!(dev["model"], "glm-5.3");
    assert!(dev["harness"].is_null(), "{dev}");
    assert_eq!(dev["state"], "live");
    assert_eq!(dev["ended_with_sleep"], false);
    let dev_last_seen: i128 = dev["last_seen"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        dev["expires_at"].as_str().unwrap().parse::<i128>().unwrap(),
        dev_last_seen + 30 * MIN_NS,
        "{dev}"
    );
    assert!(dev.get("drift").is_none(), "no drift, no drift key: {dev}");

    // Stale (expired, not taken over): the holder still stands, state says stale, the
    // expiry instant is in the past, and fields the claim never carried are null.
    let ops = &holders[1];
    assert_eq!(ops["session"], "gone-session");
    assert_eq!(ops["state"], "stale", "{ops}");
    assert_eq!(ops["harness"], "codex");
    assert!(ops["model"].is_null(), "{ops}");
    assert!(ops["account"].is_null(), "{ops}");
    assert_eq!(ops["claimed_at"], stale_at.to_string());
    assert_eq!(
        ops["expires_at"].as_str().unwrap().parse::<i128>().unwrap(),
        stale_at + 30 * MIN_NS,
        "{ops}"
    );

    // Released: the role leaves `holders` entirely, so "no holder" and "released" read the
    // same here by design — who lists standing leases only.
    f.insert_event(&json!({
        "id": "57b1000000000002", "kind": "release", "role": "ops",
        "session": "gone-session", "why": "sleep",
        "recorded_at": (stale_at + MIN_NS).to_string(),
    }));
    let who = f.who();
    let roles: Vec<&str> = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["dev"], "{who}");

    // The lean rendering of the same payload is unchanged: eight TSV fields, none empty.
    let lean = role_store::render_lean("who", &who);
    assert_eq!(lean.lines().count(), 1, "{lean}");
    assert_eq!(lean.split('\t').count(), 8, "{lean:?}");
}

// #36: the alias races. `claim` in one project of a linked pair reads the whole component,
// decides from it, and another machine changes the link before the INSERT: without the write
// guard the claim lands in this project alone while the far side keeps (or gets) its own
// holder -- two live holders across the split components -- and a `release` or `renew` of a
// lease whose rows live on the far side lands here, does nothing there, and reports success.

/// Another machine's plain connection to the same database: no faults, no bookkeeping.
struct Plain(Arc<SqliteTransport>);

impl Transport for Plain {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.0.post(url, body, headers)
    }
}

fn plain_ledger(inner: &Arc<SqliteTransport>) -> Ledger {
    Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Plain(inner.clone())),
    )
    .unwrap()
}

/// The other machine's racing write, shared with the transport that runs it: called with the
/// INSERT-carrying post's 1-based ordinal just before that post is forwarded (#36).
type RacingWrite = Arc<Mutex<Box<dyn FnMut(usize) + Send + Sync>>>;

/// Runs the other machine's write just before each INSERT into the roles table is forwarded
/// (#36): the write lands between this machine's read and its event INSERT. `inserts` counts
/// the INSERT-carrying posts, so a test can tell the first from a later one.
struct Racing {
    inner: Arc<SqliteTransport>,
    write: RacingWrite,
    inserts: Arc<Mutex<usize>>,
}

impl Transport for Racing {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("INSERT OR IGNORE INTO project_roles") {
            let nth = {
                let mut inserts = self.inserts.lock().unwrap();
                *inserts += 1;
                *inserts
            };
            (self.write.lock().unwrap())(nth);
        }
        self.inner.post(url, body, headers)
    }
}

/// A ledger over the fixture's database whose every role INSERT is preceded by `write`,
/// called with the INSERT's 1-based ordinal. The INSERT-post count comes back.
fn racing_inserts(
    inner: &Arc<SqliteTransport>,
    write: Box<dyn FnMut(usize) + Send + Sync>,
) -> (Ledger, Arc<Mutex<usize>>) {
    let inserts = Arc::new(Mutex::new(0));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Racing {
            inner: inner.clone(),
            write: Arc::new(Mutex::new(write)),
            inserts: inserts.clone(),
        }),
    )
    .unwrap();
    (ledger, inserts)
}

fn alias_from(f: &Fixture, old: &str) -> Result<memory_store::AliasOutcome, LedgerError> {
    memory_store::alias_add_with(
        f.root(),
        memory_store::AliasFrom::Project(old.into()),
        &f.ledger,
    )
}

/// Moves every role event to `old` and links the two ids: the component spans both, the rows
/// live on the far side only.
fn linked_far_side(f: &Fixture, old: &str) {
    f.query(&format!("UPDATE project_roles SET project = '{old}'"))
        .unwrap();
    alias_from(f, old).unwrap();
}

/// The other machine's alias removal through the real remove path on a plain second Ledger
/// over the same database (#36): nothing has crossed the pair at the moment it runs, so it
/// unlinks.
fn remove_alias(
    inner: &Arc<SqliteTransport>,
    root: &Path,
    old: &'static str,
) -> Box<dyn FnMut(usize) + Send + Sync> {
    let inner = inner.clone();
    let root = root.to_path_buf();
    Box::new(move |nth| {
        assert_eq!(nth, 1, "the removal lands before the first INSERT only");
        memory_store::alias_remove_with(
            &root,
            memory_store::AliasFrom::Project(old.into()),
            &plain_ledger(&inner),
        )
        .unwrap();
    })
}

/// The other machine's alias add, the same shape.
fn add_alias(
    inner: &Arc<SqliteTransport>,
    root: &Path,
    old: &'static str,
) -> Box<dyn FnMut(usize) + Send + Sync> {
    let inner = inner.clone();
    let root = root.to_path_buf();
    Box::new(move |nth| {
        assert_eq!(nth, 1, "the add lands before the first INSERT only");
        memory_store::alias_add_with(
            &root,
            memory_store::AliasFrom::Project(old.into()),
            &plain_ledger(&inner),
        )
        .unwrap();
    })
}

/// The fold over one project's rows alone: what a machine whose component is that project
/// alone would see (#36).
fn fold_alone(f: &Fixture, project: &str) -> cort::role::Cast {
    let rows = f
        .query(&format!(
            "SELECT body FROM project_roles WHERE project = '{project}'"
        ))
        .unwrap();
    let events = rows
        .iter()
        .map(|row| cort::role::parse_event(row[0]["value"].as_str().unwrap()).unwrap())
        .collect();
    cort::role::fold(events, now_ns())
}

/// #36: another machine removed the project alias between this claim's read and its INSERT.
/// The unconditional INSERT landed anyway: the claim stood in this project alone, and once
/// the far side claimed its own holder one role had two live holders across the split
/// components.
#[test]
fn claim_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = Fixture::new();
    define_card(&f, "dev");
    linked_far_side(&f, "old-repo");
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let (code, detail) = refused(
        role_store::claim_with(
            f.root(),
            "dev",
            &f.identity("session-a"),
            None,
            None,
            &racing,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved", "{detail}");
    assert!(detail["event"].as_str().is_some(), "{detail}");
    assert_eq!(*inserts.lock().unwrap(), 1);
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        0,
        "the removal landed"
    );
    // The far side claims its own holder afterwards: the two components never both show a
    // live holder created by this race.
    f.query(&raw_insert(
        "old-repo",
        &json!({
            "id": "57c1000000000001", "kind": "claim", "role": "dev",
            "session": "far-session", "host": "far-host",
            "recorded_at": now_ns().to_string(),
        }),
    ))
    .unwrap();
    assert_eq!(f.who()["holders"], json!([]), "this side holds nothing");
    let far = fold_alone(&f, "old-repo");
    let dev = &far.leases["dev"];
    assert_eq!(dev.session, "far-session");
    assert_eq!(dev.state, cort::role::LeaseState::Live);
}

/// #36: the same race on a release -- the lease it ends lives on the far side of the link.
#[test]
fn release_of_a_lease_on_the_far_side_after_a_racing_remove_refuses_reference_moved() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    linked_far_side(&f, "old-repo");
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let (code, _) = refused(
        role_store::release_with(
            f.root(),
            "dev",
            &f.identity("session-a"),
            None,
            Some("sleep".into()),
            None,
            None,
            &racing,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    // The far side's lease still stands there: the release did not reach it, and this side
    // shows no holder at all.
    let far = fold_alone(&f, "old-repo");
    assert_eq!(far.leases["dev"].state, cort::role::LeaseState::Live);
    assert_eq!(f.who()["holders"], json!([]));
}

/// #36: the same race on a renew of a lease held through the far side's rows.
#[test]
fn renew_of_a_lease_on_the_far_side_after_a_racing_remove_refuses_reference_moved() {
    let f = Fixture::new();
    f.claim("dev", "session-a").unwrap();
    linked_far_side(&f, "old-repo");
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let (code, _) = refused(
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &racing).unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    let far = fold_alone(&f, "old-repo");
    assert_eq!(far.leases["dev"].state, cort::role::LeaseState::Live);
}

/// #36: the same race on an assign -- the card it assigns for lives on the far side.
#[test]
fn assign_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = Fixture::new();
    define_card(&f, "dev");
    linked_far_side(&f, "old-repo");
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let (code, _) = refused(
        role_store::assign_with(
            f.root(),
            "dev",
            "nuc",
            &f.identity("plain"),
            Some("human"),
            None,
            &racing,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
}

/// #36: the same race on a plain define, which reads no events -- its guard reads the
/// component ids alone.
#[test]
fn define_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = Fixture::new();
    define_card(&f, "ops");
    linked_far_side(&f, "old-repo");
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), "old-repo"));
    let (code, _) = refused(
        role_store::define_with(
            f.root(),
            cort::role::DefineArgs {
                role: "dev".into(),
                duties: Some("build".into()),
                ..Default::default()
            },
            None,
            &racing,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
}

/// #36: a link ADDED in the same gap is refused the same way. The far side holds a live
/// lease this project's read could not see; without the guard the claim landed anyway and the
/// re-read withdrew it, writing two rows against a component the decision never read.
#[test]
fn claim_after_a_racing_alias_add_refuses_reference_moved() {
    let f = Fixture::new();
    f.query(&raw_insert(
        "other-repo",
        &json!({
            "id": "57c2000000000001", "kind": "claim", "role": "dev",
            "session": "far-session", "host": "far-host",
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        }),
    ))
    .unwrap();
    let before = f.events();
    let (racing, inserts) = racing_inserts(&f.inner, add_alias(&f.inner, f.root(), "other-repo"));
    let (code, _) = refused(
        role_store::claim_with(
            f.root(),
            "dev",
            &f.identity("session-a"),
            None,
            None,
            &racing,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    // The raced add stands: linked by hand again, the far side's holder is the only one.
    alias_from(&f, "other-repo").unwrap();
    let who = f.who();
    let sessions: Vec<&str> = who["holders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["session"].as_str().unwrap())
        .collect();
    assert_eq!(sessions, ["far-session"], "{who}");
}

/// #36 r2: the link appears for the events read and vanishes again. On the unfixed
/// two-statement read (component first, then events) this transport splits the read post,
/// forwards the component half, adds the far-side link, then forwards the events half -- so
/// ids {A} pair with the events of {A, far} -- and removes the link again just before the
/// INSERT, whose guard then sees the component it expects and passes. The one-statement read
/// (the component LEFT JOIN project_roles) is one snapshot: whichever side of the add it runs
/// on, the ids and the events agree, and the removal before the INSERT refuses.
struct AddVanish {
    inner: Arc<SqliteTransport>,
    root: PathBuf,
    added: Mutex<bool>,
    removed: Mutex<bool>,
}

fn half_post(req: &Value) -> Vec<u8> {
    json!({"requests": [req.clone(), {"type": "close"}]})
        .to_string()
        .into_bytes()
}

impl Transport for AddVanish {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        let text = String::from_utf8_lossy(body).into_owned();
        if text.contains("INSERT OR IGNORE INTO project_roles") {
            if !*self.removed.lock().unwrap() {
                *self.removed.lock().unwrap() = true;
                memory_store::alias_remove_with(
                    &self.root,
                    memory_store::AliasFrom::Project("old-repo".into()),
                    &plain_ledger(&self.inner),
                )
                .unwrap();
            }
            return self.inner.post(url, body, headers);
        }
        if !text.contains("WITH RECURSIVE") || !text.contains("project_roles") {
            return self.inner.post(url, body, headers);
        }
        let mut added = self.added.lock().unwrap();
        if *added {
            return self.inner.post(url, body, headers);
        }
        let add = || {
            memory_store::alias_add_with(
                &self.root,
                memory_store::AliasFrom::Project("old-repo".into()),
                &plain_ledger(&self.inner),
            )
            .unwrap();
        };
        let value: Value = serde_json::from_slice(body).unwrap();
        let requests = value["requests"].as_array().unwrap().clone();
        if requests.len() >= 3 {
            // The unfixed read: [component, events, close]. The component half forwards
            // alone (the link still absent), the link lands, then the events half.
            let first: Value =
                serde_json::from_slice(&self.inner.post(url, &half_post(&requests[0]), headers)?)
                    .unwrap();
            add();
            let second: Value =
                serde_json::from_slice(&self.inner.post(url, &half_post(&requests[1]), headers)?)
                    .unwrap();
            *added = true;
            let mut results = first["results"].as_array().unwrap().clone();
            results.pop();
            let mut tail = second["results"].as_array().unwrap().clone();
            let close = tail.pop().unwrap();
            results.push(tail.pop().unwrap());
            results.push(close);
            Ok(json!({"results": results}).to_string().into_bytes())
        } else {
            // The one-statement read: the link lands before the single snapshot.
            add();
            *added = true;
            self.inner.post(url, body, headers)
        }
    }
}

/// #36 r2: ids {A} paired with the events of {A, far} let a claim take over a far-side
/// stale lease through a guard that only ever saw {A}.
#[test]
fn a_link_that_appears_for_the_events_read_and_vanishes_again_never_pairs() {
    let f = Fixture::new();
    // A stale lease on the far side, unlinked: this project's component cannot see it.
    f.query(&raw_insert(
        "old-repo",
        &json!({
            "id": "57c4000000000001", "kind": "claim", "role": "dev",
            "session": "gone-session", "host": "old-host",
            "recorded_at": (now_ns() - 45 * 60_000_000_000).to_string(),
        }),
    ))
    .unwrap();
    let before = f.events();
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(AddVanish {
            inner: f.inner.clone(),
            root: f.root().to_path_buf(),
            added: Mutex::new(false),
            removed: Mutex::new(false),
        }),
    )
    .unwrap();
    let (code, _) = refused(
        role_store::claim_with(
            f.root(),
            "dev",
            &f.identity("session-a"),
            None,
            None,
            &ledger,
        )
        .unwrap_err(),
    );
    assert_eq!(code, "reference_moved");
    assert_eq!(f.events(), before, "nothing was written");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        0,
        "the link vanished again before the INSERT"
    );
}

/// #36's one ungated write: the withdrawal of a claim this command has just written must land
/// beside that claim in the same project whatever the component did meanwhile. The rival's
/// claim lands just before ours is forwarded; the link is removed just before the withdrawal's
/// INSERT; the withdrawal still lands. Every `dev` row lives in this project and the link's
/// own reason (an `ops` card) on the far side, so the raced removal is legal: it separates
/// nothing.
#[test]
fn a_lost_claim_withdrawal_lands_even_when_the_link_was_removed_after_the_claim() {
    let f = Fixture::new();
    let ops = define_card(&f, "ops");
    let ops_id = ops["definition"]["definition_id"].as_str().unwrap();
    f.query(&format!(
        "UPDATE project_roles SET project = 'old-repo' WHERE id = '{ops_id}'"
    ))
    .unwrap();
    alias_from(&f, "old-repo").unwrap();
    define_card(&f, "dev");
    let rival = json!({
        "id": "57c3000000000001", "kind": "claim", "role": "dev",
        "session": "earlier-session", "host": "other-host",
        "recorded_at": (now_ns() - 2_000_000_000).to_string(),
    });
    let project = memory_store::project(f.root()).unwrap();
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let rival_project = project.clone();
    let (racing, _inserts) = racing_inserts(
        &f.inner,
        Box::new(move |nth| match nth {
            // The rival's claim lands just before ours is forwarded; its earlier recorded_at
            // wins the fold either way.
            1 => {
                let insert = json!({
                    "requests": [
                        {"type":"execute","stmt":{"sql": raw_insert(&rival_project, &rival), "args":[]}},
                        {"type":"close"}
                    ]
                })
                .to_string();
                inner
                    .post("https://example.test", insert.as_bytes(), &[])
                    .unwrap();
            }
            // The removal lands just before the withdrawal's INSERT: the link is gone, and
            // the withdrawal is not gated on the component.
            2 => {
                memory_store::alias_remove_with(
                    &root,
                    memory_store::AliasFrom::Project("old-repo".into()),
                    &plain_ledger(&inner),
                )
                .unwrap();
            }
            _ => panic!("two role INSERTs only, saw {nth}"),
        }),
    );
    match role_store::claim_with(
        f.root(),
        "dev",
        &f.identity("session-late"),
        None,
        None,
        &racing,
    )
    .unwrap_err()
    {
        LedgerError::Refused { code, message, .. } => {
            assert_eq!(code, "role_held", "{message}");
            let id = f
                .events()
                .iter()
                .find(|e| e["kind"] == "claim" && e["session"] == "session-late")
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(
                message.contains(&format!(
                    "claim event {id} and its lost_claim release were written"
                )),
                "{message}"
            );
        }
        other => panic!("expected role_held, got {other:?}"),
    }
    // The withdrawal really landed, in this project, beside the claim it withdraws.
    let release = f
        .query("SELECT project, body FROM project_roles")
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row[0]["value"].as_str().unwrap().to_string(),
                serde_json::from_str::<Value>(row[1]["value"].as_str().unwrap()).unwrap(),
            )
        })
        .find(|(_, event)| event["why"] == "lost_claim")
        .expect("the withdrawal landed");
    assert_eq!(release.0, project);
    assert_eq!(release.1["role"], "dev");
    assert_eq!(release.1["session"], "session-late");
    assert_eq!(
        memory_store::alias_list_with(f.root(), &f.ledger)
            .unwrap()
            .aliases
            .len(),
        0,
        "the removal landed"
    );
}

/// #36's honest case: an intact link lets every verb work across it, the card and the lease
/// rows living on the far side.
#[test]
fn an_intact_link_lets_every_role_verb_work_across_it() {
    let f = Fixture::new();
    define_card(&f, "dev");
    linked_far_side(&f, "old-repo");
    // A define written across the intact link, into this project, with the card of `dev`
    // living on the far side.
    let out = define_card(&f, "ops");
    assert_eq!(out["outcome"], "defined", "{out}");
    let show = role_store::show_with(f.root(), Some("dev"), &f.ledger).unwrap();
    assert_eq!(show["role"]["duties"], "a card", "{show}");
    let out = f.assign("dev", "nuc", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "assigned", "{out}");
    let out = f.claim("dev", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    assert_eq!(out["lease"]["session"], "session-a", "{out}");
    let renewed =
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(renewed["roles"], json!(["dev"]), "{renewed}");
    release_own(&f, "dev", "session-a");
    assert!(f.who()["holders"].as_array().unwrap().is_empty());
    role_store::unassign_with(
        f.root(),
        "dev",
        "nuc",
        &f.identity("plain"),
        Some("human"),
        None,
        &f.ledger,
    )
    .unwrap();
    let out = undefine(&f, "dev", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "undefined", "{out}");
}

/// #36's other honest case: an unlinked project keeps working under the same guard.
#[test]
fn an_unlinked_project_still_works_under_the_write_guard() {
    let f = Fixture::new();
    define_card(&f, "dev");
    let out = f.assign("dev", "nuc", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "assigned", "{out}");
    let out = f.claim("dev", "session-a").unwrap();
    assert_eq!(out["outcome"], "claimed", "{out}");
    let renewed =
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap();
    assert_eq!(renewed["roles"], json!(["dev"]), "{renewed}");
    release_own(&f, "dev", "session-a");
    role_store::unassign_with(
        f.root(),
        "dev",
        "nuc",
        &f.identity("plain"),
        Some("human"),
        None,
        &f.ledger,
    )
    .unwrap();
    let out = undefine(&f, "dev", "plain", Some("human")).unwrap();
    assert_eq!(out["outcome"], "undefined", "{out}");
}

/// Two stale leases of one session, both the renew loop's to write (#36 r2's defect-5 tests).
fn two_stale_leases(f: &Fixture) {
    for (id, role) in [("57d5e00000000001", "dev"), ("57d5e00000000002", "ops")] {
        f.insert_event(&json!({
            "id": id, "kind": "claim", "role": role,
            "session": "session-a", "host": "old-host",
            "recorded_at": (now_ns() - 45 * 60_000_000_000).to_string(),
        }));
    }
}

/// #36 r2: the renew of `dev` landed; the renew of `ops` never did. The error must name the
/// renewal that was written and must not reach the CLI's "nothing was written" text.
#[test]
fn a_partial_renew_that_was_not_recorded_names_the_renewal_that_landed() {
    let f = Fixture::new();
    two_stale_leases(&f);
    // Post 1 the read, 2 the renew of dev (lands), 3 the renew of ops: lost, never landing.
    f.arm(3, Action::TimeoutOnly);
    let error = message(
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap_err(),
    );
    assert!(error.contains("renew of dev WAS written"), "{error}");
    assert!(error.contains("was not"), "{error}");
    assert!(!error.contains("nothing was written"), "{error}");
    assert_eq!(f.kinds(), ["claim", "claim", "renew"], "{:?}", f.events());
}

/// #36 r2: the renew of `ops` may or may not have landed. The error keeps that uncertainty
/// and still names the renewal of `dev` that did land.
#[test]
fn a_partial_renew_with_an_unknown_outcome_keeps_it_uncertain() {
    let f = Fixture::new();
    two_stale_leases(&f);
    // Posts 3 (the ops renew insert) and 4 (its read-back) both lost.
    f.arm(3, Action::TimeoutOnly);
    f.arm(4, Action::TimeoutOnly);
    let error = message(
        role_store::renew_with(f.root(), &f.identity("session-a"), None, &f.ledger).unwrap_err(),
    );
    assert!(error.contains("renew of dev WAS written"), "{error}");
    assert!(
        error.contains("may or may not have been written"),
        "{error}"
    );
    assert!(!error.contains("nothing was written"), "{error}");
    assert_eq!(f.kinds(), ["claim", "claim", "renew"], "{:?}", f.events());
}

/// #36 r2: the link moved after the first renewal. The refusal keeps its code (wake matches
/// it) and names the renewal that landed before it.
#[test]
fn a_partial_renew_refused_for_a_moved_link_names_the_renewal_that_landed() {
    let f = Fixture::new();
    // The link's own reason (a web card) on the far side; every dev and ops row stays here,
    // so the raced removal is legal.
    let web = define_card(&f, "web");
    let web_id = web["definition"]["definition_id"].as_str().unwrap();
    f.query(&format!(
        "UPDATE project_roles SET project = 'old-repo' WHERE id = '{web_id}'"
    ))
    .unwrap();
    alias_from(&f, "old-repo").unwrap();
    two_stale_leases(&f);
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let (racing, _inserts) = racing_inserts(
        &f.inner,
        Box::new(move |nth| match nth {
            // The renew of dev: the link still stands.
            1 => {}
            // Just before the renew of ops: the link is gone.
            2 => {
                memory_store::alias_remove_with(
                    &root,
                    memory_store::AliasFrom::Project("old-repo".into()),
                    &plain_ledger(&inner),
                )
                .unwrap();
            }
            _ => panic!("two renew INSERTs only, saw {nth}"),
        }),
    );
    match role_store::renew_with(f.root(), &f.identity("session-a"), None, &racing).unwrap_err() {
        LedgerError::Refused {
            code: "reference_moved",
            message,
            ..
        } => {
            assert!(message.contains("renew of dev WAS written"), "{message}");
            assert!(!message.contains("nothing was written"), "{message}");
            assert!(message.contains("run it again"), "{message}");
        }
        other => panic!("expected reference_moved, got {other:?}"),
    }
    // The web define (the link's reason), the two stale claims, and dev's renew: ops holds
    // its stale claim unrenewed.
    assert_eq!(
        f.kinds(),
        ["define", "claim", "claim", "renew"],
        "{:?}",
        f.events()
    );
}
