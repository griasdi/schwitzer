//! The MCP tools whole, against an in-process server: alice's tools over her real client, bob
//! as the second member who makes the human decisions.

use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use rmcp::model::CallToolResult;
use schwitzer_client::Client;
use schwitzer_proto::{Decision, Request, Response, RoomId, RoomState, Stage, Task};
use schwitzer_server::{Options, Server};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::broadcast::error::RecvError;

use super::*;
use crate::lanes::FastLane;

const WAIT: Duration = Duration::from_secs(10);

/// A server on loopback and the room "crew" with the project "app": alice created both, bob
/// joined. `tools` are alice's.
struct Live {
    server: Server,
    alice: Client,
    bob: Client,
    room: RoomId,
    tools: Tools,
    events: mpsc::Receiver<McpEvent>,
    _dir: TempDir,
}

impl Live {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let server = schwitzer_server::start(Options {
            listen: "127.0.0.1:0".parse().unwrap(),
            public_host: "127.0.0.1".into(),
            data_dir: dir.path().join("server"),
            releases: None,
        })
        .await
        .unwrap();
        let alice = Client::start(&dir.path().join("alice"), "alice".into()).unwrap();
        let bob = Client::start(&dir.path().join("bob"), "bob".into()).unwrap();
        let key = alice
            .create_room(server.addr.clone(), "crew".into())
            .await
            .unwrap();
        let room = RoomId::of(&key.token);
        bob.join_room(key).await.unwrap();
        let created = alice
            .request(
                room,
                Request::CreateProject {
                    room,
                    name: "app".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(created, Response::Project(_)), "{created:?}");
        let (tx, events) = mpsc::channel(8);
        let tools = Tools::new(
            alice.clone(),
            dir.path().join("app"),
            FastLane::default(),
            tx,
        );
        let live = Self {
            server,
            alice,
            bob,
            room,
            tools,
            events,
            _dir: dir,
        };
        live.until(|s| !s.projects.is_empty() && s.members.len() == 2)
            .await;
        live
    }

    /// alice's state of the room once `f` holds for it, so the tools see what bob did.
    async fn until(&self, f: impl Fn(&RoomState) -> bool) -> RoomState {
        let mut rx = self.alice.subscribe();
        let wait = async {
            loop {
                let state =
                    self.alice.rooms().into_iter().find_map(|(key, state)| {
                        state.filter(|_| RoomId::of(&key.token) == self.room)
                    });
                if let Some(state) = state.filter(|s| f(s)) {
                    return state;
                }
                match rx.recv().await {
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => panic!("alice's events closed"),
                }
            }
        };
        tokio::time::timeout(WAIT, wait)
            .await
            .expect("alice's room never got there")
    }

    /// bob proposes `title` to "app".
    async fn bob_proposes(&self, title: &str) -> Task {
        let project = self.until(|s| !s.projects.is_empty()).await.projects[0].id;
        let response = self
            .bob
            .request(
                self.room,
                Request::Propose {
                    room: self.room,
                    project,
                    title: title.into(),
                    body: "body".into(),
                    waits_for: Vec::new(),
                },
            )
            .await
            .unwrap();
        let Response::Task(task) = response else {
            panic!("expected a task, got {response:?}");
        };
        let number = task.number;
        self.until(|s| s.task(number).is_some()).await;
        task
    }

    /// bob makes `decision` on task `number`.
    async fn bob_decides(&self, number: u64, decision: Decision) {
        self.bob
            .request(
                self.room,
                Request::Decide {
                    room: self.room,
                    task: number,
                    decision,
                },
            )
            .await
            .unwrap();
    }

    async fn finish(self) {
        self.alice.shutdown();
        self.bob.shutdown();
        self.server.shutdown().await;
    }
}

/// Whether the call failed, and its text.
fn text(r: &CallToolResult) -> (bool, String) {
    let v = serde_json::to_value(r).unwrap();
    (
        v["isError"] == Value::Bool(true),
        v["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

/// The JSON of a successful call.
fn ok_json(r: &CallToolResult) -> Value {
    let (failed, text) = text(r);
    assert!(!failed, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_that_cannot_block_its_task_still_exists() {
    let live = Live::new().await;
    live.bob_proposes("old").await;
    live.bob_decides(1, Decision::Reject).await;
    live.until(|s| s.task(1).is_some_and(|t| t.stage == Stage::Rejected))
        .await;
    let answer = live
        .tools
        .propose(Parameters(ProposeArgs {
            room: None,
            project: None,
            title: "new".into(),
            body: String::new(),
            idea: None,
            waits_for: Vec::new(),
            blocks: Some(1),
        }))
        .await;
    let json = ok_json(&answer);
    assert_eq!(json["number"], 2);
    let error = json["blocks_error"].as_str().unwrap();
    assert!(error.starts_with("#1 does not wait for #2: "), "{error}");
    live.until(|s| s.task(2).is_some()).await;
    live.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn decisions_outside_the_fast_lane_are_refused_until_it_is_on() {
    let mut live = Live::new().await;
    live.bob_proposes("lane").await;
    let accept = || {
        Parameters(DecideArgs {
            room: None,
            task: 1,
            decision: DecisionArg::Accept,
        })
    };
    let (failed, refusal) = text(&live.tools.decide(accept()).await);
    assert!(failed);
    assert!(
        refusal.starts_with("The fast lane is off for task #1"),
        "{refusal}"
    );
    let state = live.until(|s| s.task(1).is_some()).await;
    assert_eq!(state.task(1).unwrap().stage, Stage::Proposed);

    let (failed, on) = text(
        &live
            .tools
            .set_fast_lane(Parameters(SetFastLaneArgs {
                room: None,
                task: 1,
                on: true,
            }))
            .await,
    );
    assert!(!failed, "{on}");
    assert_eq!(live.events.next().await, Some(McpEvent::LanesChanged));
    let json = ok_json(&live.tools.decide(accept()).await);
    assert_eq!(json["stage"], "accepted");
    live.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn settling_a_suggestion_outside_the_fast_lane_is_refused() {
    let live = Live::new().await;
    live.bob_proposes("rewrite me").await;
    let suggested = live
        .tools
        .suggest_revision(Parameters(SuggestRevisionArgs {
            room: None,
            task: 1,
            part: PartArg::Details,
            version: 1,
            title: Some("rewritten".into()),
            text: "better body".into(),
            note: String::new(),
            agent: "bot".into(),
        }))
        .await;
    ok_json(&suggested);
    let state = live
        .until(|s| s.task(1).is_some_and(|t| !t.suggestions.is_empty()))
        .await;
    let id = state.task(1).unwrap().suggestions[0].id;
    let (failed, refusal) = text(
        &live
            .tools
            .settle_suggestion(Parameters(SettleSuggestionArgs {
                room: None,
                task: 1,
                suggestion: id,
                apply: true,
            }))
            .await,
    );
    assert!(failed);
    assert!(
        refusal.starts_with("The fast lane is off for task #1"),
        "{refusal}"
    );
    let state = live.until(|s| s.task(1).is_some()).await;
    assert_eq!(state.task(1).unwrap().title, "rewrite me");
    live.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_answers_with_the_marker_line_and_claims_the_task() {
    let live = Live::new().await;
    live.bob_proposes("plan me").await;
    live.bob_decides(1, Decision::Accept).await;
    live.until(|s| s.task(1).is_some_and(|t| t.stage == Stage::Accepted))
        .await;
    let (failed, answer) = text(
        &live
            .tools
            .claim(Parameters(ClaimArgs {
                room: None,
                work: WorkArg::Plan,
                task: Some(1),
                project: None,
                agent: "bot".into(),
            }))
            .await,
    );
    assert!(!failed, "{answer}");
    let state = live
        .until(|s| s.task(1).is_some_and(|t| t.claim.is_some()))
        .await;
    let token = state.task(1).unwrap().claim.as_ref().unwrap().token;
    assert_eq!(
        answer.lines().next(),
        Some(crate::sessions::marker_line(&token).as_str())
    );
    live.finish().await;
}
