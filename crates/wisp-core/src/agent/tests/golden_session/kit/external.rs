use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use wisp_protocol::log::{JsonType, UnknownKind, UnknownRecord};
use wisp_protocol::{TodoStatus, ToolAction};

use super::*;
use crate::acp::SLOW_START;
use crate::agent::external::{AFTER_PROMPT_GATE, AFTER_SNAPSHOT_GATE, BEFORE_PROMPT_GATE, Gate};
use crate::test_guard::{acp_unknowns, external_launch, gone, is_turn_end, pid_in, text};

const RPC_ERR: &str = "Antigravity reported an error (code -32005).";

async fn start_external(
    case: &str,
    scenario: &str,
    limit: Option<Duration>,
) -> (Env, MemoryStore, Arc<Fake>, Session) {
    let env = Env::new(case);
    fs::write(env.work().join("AGENTS.md"), "Answer briefly.\n").unwrap();
    fs::write(env.work().join("acp-scenario"), scenario).unwrap();
    let mut launch = external_launch(&env.work());
    if let Some(limit) = limit {
        launch.start_limit = limit;
    }
    let fake = Fake::with(
        Knobs {
            external: Some(launch),
            ..Knobs::default()
        },
        Vec::new(),
    );
    let store = MemoryStore::default();
    let kit = kit_with(fake.clone(), &env, &store);
    let built = kit.build(spec(kit::Start::Fresh)).await.unwrap();
    assert!(built.agent.toolbox().is_empty());
    (env, store, fake, Session::start(built.agent))
}

fn received(env: &Env) -> Vec<Value> {
    fs::read_to_string(env.work().join("acp-received.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn method_frames(env: &Env, method: &str) -> Vec<Value> {
    received(env)
        .into_iter()
        .filter(|frame| frame["method"] == method)
        .collect()
}

fn turn_ends(events: &[AgentEvent]) -> Vec<&TurnOutcome> {
    pick!(events, AgentEvent::TurnEnded { outcome, .. } => outcome)
}

fn logged_ends(store: &MemoryStore) -> Vec<TurnOutcome> {
    pick!(log_events(store), LogEvent::TurnEnded { outcome, .. } => outcome)
}

fn assert_nothing_committed(store: &MemoryStore) {
    let logged = log_events(store);
    assert!(pick!(&logged, LogEvent::InputCommitted { .. } => ()).is_empty());
    assert!(pick!(&logged, LogEvent::MessageCommitted { .. } => ()).is_empty());
}

fn assert_no_canaries(store: &MemoryStore, seen: &[AgentEvent]) {
    let wire = serde_json::to_string(seen).unwrap();
    let log = serde_json::to_string(&records(store)).unwrap();
    for text in [&wire, &log] {
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("canary"), "{text}");
        assert!(!lower.contains("signed.example"), "{text}");
    }
}

async fn finish_turn(mut session: Session) -> (Agent, Vec<AgentEvent>) {
    let mut seen = session.until(is_turn_end).await;
    let (agent, rest) = session.finish().await;
    seen.extend(rest);
    (agent, seen)
}

async fn run_one(
    case: &str,
    scenario: &str,
    prompt: &str,
) -> (Env, MemoryStore, Agent, Vec<AgentEvent>) {
    let (env, store, _, session) = start_external(case, scenario, None).await;
    session.send(ClientCommand::send("u1", prompt)).await;
    let (agent, seen) = finish_turn(session).await;
    (env, store, agent, seen)
}

fn assert_completed(events: &[AgentEvent], want_committed: bool) {
    assert_completed_as(events, StopReason::EndTurn, want_committed);
}

fn assert_completed_as(events: &[AgentEvent], want_stop: StopReason, want_committed: bool) {
    let ends = turn_ends(events);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(
        matches!(
            ends[0],
            TurnOutcome::Completed {
                stop_reason,
                usage: None,
                cost: None,
                committed,
                steps: 1,
                tool_calls: 0,
                ..
            } if *stop_reason == want_stop && *committed == want_committed
        ),
        "{:?}",
        ends[0]
    );
}

fn assert_cancelled(events: &[AgentEvent]) {
    let ends = turn_ends(events);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(
        matches!(
            ends[0],
            TurnOutcome::Cancelled {
                usage: None,
                cost: None,
                committed_steps: 0,
            }
        ),
        "{:?}",
        ends[0]
    );
}

fn assert_error(events: &[AgentEvent], want_kind: ErrorKind, want_msg: &str) {
    let ends = turn_ends(events);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(
        matches!(
            ends[0],
            TurnOutcome::Error {
                kind,
                message,
                usage: None,
                cost: None,
                committed_steps: 0,
                offer: None,
                ..
            } if *kind == want_kind && message == want_msg
        ),
        "{:?}",
        ends[0]
    );
}

fn is_text_delta(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::TextDelta { .. })
}

fn is_step_end(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::StepEnded { .. })
}

fn is_delta(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta { .. } | AgentEvent::ThinkingDelta { .. }
    )
}

fn accepted_id(wanted: &'static str) -> impl Fn(&AgentEvent) -> bool {
    move |e| matches!(e, AgentEvent::InputAccepted { id, .. } if id.0 == wanted)
}

fn assert_held(events: &[AgentEvent], want: &str) {
    let held = pick!(events, AgentEvent::InputHeld { ids, .. } => ids);
    let gone = pick!(events, AgentEvent::InputWithdrawn { ids, .. } => ids);
    let has = |groups: &[&Vec<InputId>]| groups.iter().any(|g| g.iter().any(|id| id.0 == want));
    assert!(has(&held), "{events:?}");
    assert!(!has(&gone), "{events:?}");
}

async fn wait_reaped(env: &Env) {
    let pid = pid_in(&env.work().join("acp-agent.pid")).await;
    let raw = Pid::from_raw(pid);
    let reaped = || raw.is_none_or(|p| test_kill_process(p) == Err(Errno::SRCH));
    assert!(until(reaped).await);
    tokio::time::sleep(Duration::from_millis(20)).await;
}

async fn wait_post_turn(env: &Env) {
    pid_in(&env.work().join("acp-agent.pid")).await;
    fs::write(env.work().join("acp-post-turn"), "1").unwrap();
    wait_reaped(env).await;
}

fn arm_gate(
    slot: &'static std::thread::LocalKey<std::cell::RefCell<Option<Gate>>>,
    wait_queued: usize,
) -> Arc<tokio::sync::Barrier> {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let gate = Gate {
        barrier: barrier.clone(),
        wait_queued,
    };
    slot.with(|cell| *cell.borrow_mut() = Some(gate));
    barrier
}

#[tokio::test]
async fn external_turn_with_image_commits_note_and_reply_and_logs_session() {
    let (env, store, fake, mut session) = start_external("ext-image", "hello", None).await;
    let cmd = with_images("u1", "describe this", vec![image()]);
    session.send(cmd).await;
    let mut seen = session.until(is_turn_end).await;
    let pid = pid_in(&env.work().join("acp-agent.pid")).await;
    let (agent, rest) = session.finish().await;
    seen.extend(rest);

    assert!(gone(pid).await);
    assert!(fake.sent().is_empty());
    assert!(agent.toolbox().is_empty());

    let note = "[image #1 couldn't be processed: this model can't take it]";
    let prompts = method_frames(&env, "session/prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0]["params"]["prompt"],
        json!([
            {"type": "text", "text": note},
            {"type": "text", "text": "describe this"},
        ])
    );

    let reply = "I'll analyze your code for potential issues. Let me examine it...";
    assert_eq!(
        pick!(&seen, AgentEvent::ThinkingDelta { index: 0, text } => text.as_str()),
        ["thinking"]
    );
    assert_eq!(
        pick!(&seen, AgentEvent::TextDelta { index: 1, text } => text.as_str()),
        [reply]
    );
    assert!(seen.contains(&AgentEvent::BlockStopped { index: 0 }));
    assert!(seen.contains(&AgentEvent::BlockStopped { index: 1 }));
    assert_eq!(
        pick!(&seen, AgentEvent::AttachmentsWithdrawn { step, .. } => *step),
        [1]
    );

    assert_completed(&seen, true);
    assert_eq!(logged_ends(&store).len(), 1);

    let history = agent.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, Role::User);
    assert_eq!(history[0].content, [text(note), text("describe this")]);
    assert_eq!(history[1].role, Role::Assistant);
    assert_eq!(history[1].content, [text(reply)]);

    let logged = log_events(&store);
    assert_eq!(
        pick!(&logged, LogEvent::AcpSession { session_id } => session_id.as_str()),
        ["sess_abc123def456"]
    );
    assert_eq!(
        pick!(&logged, LogEvent::AttachmentsWithdrawn { turn, step, .. } => (*turn, *step)),
        [(1, 1)]
    );
    let updates = pick!(
        &logged,
        LogEvent::AcpUnknown(UnknownRecord {
            kind: UnknownKind::UnknownUpdate,
            ..
        }) => ()
    );
    assert_eq!(updates.len(), 1);
    assert!(seen.iter().any(|e| matches!(
        e,
        AgentEvent::ContextChanged {
            used: 53_000,
            used_estimated: false,
            next: 53_000,
            window: Some(200_000),
            compact_at: None,
            meter_limit: None,
            auto_compact: false,
            ..
        }
    )));
    assert_eq!(
        pick!(
            &seen,
            AgentEvent::SessionNamed { name, cost } => (name.as_deref(), cost.is_some())
        ),
        [(Some("Implement user authentication"), false)]
    );
    let want_named = LogEvent::SessionNamed {
        name: Some("Implement user authentication".to_owned()),
        detail: None,
        usage: None,
        cost_usd: None,
        list_usd: None,
        model: None,
        lower_bound: false,
    };
    let named = pick!(&logged, event @ LogEvent::SessionNamed { .. } => event);
    assert_eq!(named, [&want_named]);
    let want_todos = [
        "Analyze the existing codebase structure",
        "Identify components that need refactoring",
        "Create unit tests for critical functions",
    ]
    .map(|text| TodoItem {
        text: text.to_owned(),
        status: TodoStatus::Pending,
        section: None,
    });
    assert_eq!(
        pick!(
            &seen,
            AgentEvent::TodosUpdated { call_id, items } => (call_id.as_deref(), items.as_slice())
        ),
        [(None, want_todos.as_slice())]
    );
    assert!(pick!(&logged, LogEvent::TodosUpdated { .. } => ()).is_empty());
    let view = agent.view(&records(&store));
    assert_eq!(
        pick!(
            &view.events,
            AgentEvent::TodosUpdated { call_id, items } => (call_id.as_deref(), items.as_slice())
        ),
        [(None, want_todos.as_slice())]
    );
    let read_cards = pick!(
        &seen,
        AgentEvent::ToolCallRequested { display: d, .. } => (&d.action, d.title.as_deref())
    );
    assert_eq!(
        read_cards,
        [(&ToolAction::Read, Some("Reading configuration file"))]
    );
    let wire = serde_json::to_string(&seen).unwrap();
    assert!(!wire.contains("0.045"), "{wire}");
}

#[tokio::test]
async fn external_errors_before_and_after_updates_commit_nothing_and_end_once() {
    let (env, store, _, mut session) = start_external("ext-rpc", "prompt-rpc-error", None).await;
    session.send(ClientCommand::send("u1", "first")).await;
    let first = session.until(is_turn_end).await;
    assert_nothing_committed(&store);
    assert_error(&first, ErrorKind::Server, RPC_ERR);
    let second = session.turn("u2", "second").await;
    let (agent, rest) = session.finish().await;
    assert_eq!(turn_ends(&second).len(), 1);
    assert!(turn_ends(&rest).is_empty());
    assert_eq!(agent.history().len(), 2);
    assert_eq!(method_frames(&env, "initialize").len(), 1);
    assert_eq!(method_frames(&env, "session/prompt").len(), 2);
    assert_no_canaries(&store, &first);

    for (case, scenario, kind, msg, expect_partial) in [
        (
            "ext-exit",
            "text-then-exit",
            ErrorKind::Other,
            "Antigravity stopped (exit code 7). Your next message starts it again.",
            Some("partial before exit"),
        ),
        (
            "ext-malformed",
            "malformed",
            ErrorKind::InvalidResponse,
            "Antigravity sent a reply Wisp couldn't read.",
            None,
        ),
    ] {
        let (_env, store, agent, seen) = run_one(case, scenario, "go").await;

        assert_nothing_committed(&store);
        assert!(agent.history().is_empty());
        assert_error(&seen, kind, msg);
        let partials = pick!(
            log_events(&store),
            LogEvent::TurnEnded { partial_output, .. } => partial_output
        );
        assert_eq!(partials, [expect_partial.map(str::to_owned)], "{case}");
        if scenario == "text-then-exit" {
            let step_at = seen.iter().position(is_step_end).unwrap();
            let req = pick!(
                &seen,
                AgentEvent::ToolCallRequested { call_id, .. } => call_id.as_str()
            );
            let all_fin = pick!(&seen, AgentEvent::ToolCallFinished { .. } => ());
            let fin = pick!(
                &seen[..step_at],
                AgentEvent::ToolCallFinished { call_id, outcome, .. } => (call_id.as_str(), outcome)
            );
            assert_eq!(req.len(), 1);
            assert_eq!(all_fin.len(), 1);
            assert_eq!(fin, [(req[0], &ToolOutcome::Cancelled)]);
        }
        assert_no_canaries(&store, &seen);
    }
}

#[tokio::test]
async fn external_esc_stops_agy_and_next_turn_restarts_while_idle_esc_is_quiet() {
    let (env, store, fake, mut session) = start_external("ext-esc", "gate-prompt", None).await;
    session.send(ClientCommand::send("u1", "first")).await;
    session.until(is_text_delta).await;
    let pid1 = pid_in(&env.work().join("acp-agent.pid")).await;
    session.send(ClientCommand::Cancel).await;
    let cancelled = session.until(is_turn_end).await;

    assert!(gone(pid1).await);
    assert_nothing_committed(&store);
    assert_cancelled(&cancelled);

    session.send(ClientCommand::Cancel).await;
    let req = RequestId(7);
    let describe = ClientCommand::DescribeSession {
        request: req,
        tail: false,
    };
    session.send(describe).await;
    let is_snap = |e: &AgentEvent| matches!(e, AgentEvent::SessionSnapshot { .. });
    let idle = session.until(is_snap).await;
    assert!(turn_ends(&idle).is_empty());
    assert_eq!(logged_ends(&store).len(), 1);

    session.send(ClientCommand::send("u2", "second")).await;
    session.until(is_text_delta).await;
    let queued = ClientCommand::send("u3", "typed during turn");
    session.send(queued).await;
    session.until(accepted_id("u3")).await;
    fs::write(env.work().join("acp-release"), "go").unwrap();
    let second = session.until(is_turn_end).await;
    let third = session.until(is_turn_end).await;
    let (agent, rest) = session.finish().await;

    assert_completed(&second, true);
    assert_completed(&third, true);
    assert!(turn_ends(&rest).is_empty());
    assert_eq!(logged_ends(&store).len(), 3);
    assert_eq!(agent.history().len(), 4);
    assert_eq!(agent.history()[2].content, [text("typed during turn")]);
    assert_eq!(agent.history()[3].content, [text("in flight")]);
    let (_, _, _, rebuilt) = reopen_with(&store, fake);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
    assert_eq!(method_frames(&env, "initialize").len(), 2);

    let prompts = method_frames(&env, "session/prompt");
    assert_eq!(prompts.len(), 3);
    assert_eq!(
        prompts[1]["params"]["prompt"],
        json!([{"type": "text", "text": "second"}])
    );
    assert_eq!(
        prompts[2]["params"]["prompt"],
        json!([{"type": "text", "text": "typed during turn"}])
    );
}

#[tokio::test]
async fn external_startup_esc_and_timeout_end_once_with_no_child_left() {
    let (env, store, _, session) = start_external("ext-start-esc", "silent-init", None).await;
    session.send(ClientCommand::send("u1", "hello")).await;
    let pid = pid_in(&env.work().join("acp-agent.pid")).await;
    session.send(ClientCommand::Cancel).await;
    let (_, seen) = finish_turn(session).await;

    assert!(gone(pid).await);
    assert_nothing_committed(&store);
    assert_cancelled(&seen);
    assert_eq!(logged_ends(&store).len(), 1);

    let limit = Some(Duration::from_millis(400));
    let (env, store, _, session) = start_external("ext-timeout", "silent-init", limit).await;
    session.send(ClientCommand::send("u1", "hello")).await;
    let (_, seen) = finish_turn(session).await;

    if let Some(pid) = fs::read_to_string(env.work().join("acp-agent.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
    {
        assert!(gone(pid).await);
    }
    assert_nothing_committed(&store);
    assert_error(&seen, ErrorKind::Timeout, SLOW_START);
    assert_eq!(logged_ends(&store).len(), 1);
}

#[tokio::test]
async fn external_unknown_data_and_permissions_stay_tagged_without_canaries() {
    let scenario = "unknown-and-method";
    let (_env, store, _, mut session) = start_external("ext-unknown", scenario, None).await;
    let mut seen = session.turn("u1", "probe").await;
    let (_, rest) = session.finish().await;
    seen.extend(rest);
    assert_no_canaries(&store, &seen);

    let unknowns = pick!(log_events(&store), LogEvent::AcpUnknown(record) => record);
    let expected: Vec<UnknownRecord> = acp_unknowns::unknown_and_method(None, None)
        .into_iter()
        .map(|(method, mut record)| {
            record.method = method.map(str::to_owned);
            record
        })
        .collect();
    assert_eq!(unknowns, expected);

    let (env, _, _, seen) = run_one("ext-perm", "permissions", "run").await;
    let asked = |e: &AgentEvent| matches!(e, AgentEvent::QuestionAsked { .. });
    assert!(!seen.iter().any(asked));
    assert_completed(&seen, false);
    let cancelled = json!({"outcome": {"outcome": "cancelled"}});
    let frames = received(&env);
    for id in ["ask-1", "ask-2"] {
        let reply = frames
            .iter()
            .find(|frame| frame["id"] == id && frame.get("result").is_some())
            .unwrap();
        assert_eq!(reply["result"], cancelled);
    }
}

#[tokio::test]
async fn external_followup_survives_esc_error_and_startup_to_run_next_turn() {
    for (case, scenario, err_case) in [
        ("ext-b2-esc", "gate-prompt", false),
        ("ext-b2-err", "prompt-rpc-error", true),
    ] {
        let (env, _, _, mut session) = start_external(case, scenario, None).await;
        let gate = |name| fs::write(env.work().join(name), "1").unwrap();
        if err_case {
            gate("acp-gate");
        }
        session.send(ClientCommand::send("u1", "first")).await;
        session.until(is_text_delta).await;
        session.send(ClientCommand::send("u2", "follow")).await;
        session.until(accepted_id("u2")).await;
        if err_case {
            gate("acp-release");
        } else {
            session.send(ClientCommand::Cancel).await;
        }
        let first = session.until(is_turn_end).await;
        if err_case {
            assert_error(&first, ErrorKind::Server, RPC_ERR);
        } else {
            assert_cancelled(&first);
            gate("acp-release");
        }
        assert_held(&first, "u2");
        session.send(ClientCommand::Release).await;
        let (agent, next) = finish_turn(session).await;
        assert_completed(&next, true);
        assert_eq!(agent.history()[0].content, [text("follow")], "{case}");
    }

    let (env, _, _, mut session) = start_external("ext-b2-start", "gate-init", None).await;
    session.send(ClientCommand::send("u1", "first")).await;
    pid_in(&env.work().join("acp-agent.pid")).await;
    session.send(ClientCommand::send("u2", "during")).await;
    session.until(accepted_id("u2")).await;
    fs::write(env.work().join("acp-release"), "1").unwrap();
    assert_completed(&session.until(is_turn_end).await, true);
    let (agent, second) = finish_turn(session).await;
    assert_completed(&second, true);
    assert_eq!(agent.history()[2].content, [text("during")]);
}

#[tokio::test]
async fn external_boundary_unknowns_restart_after_exit_and_answer_beats_eof() {
    use JsonType::*;
    use UnknownKind::*;

    let (_, store, agent, seen) = run_one("ext-init-err", "init-error", "hi").await;
    assert!(agent.history().is_empty());
    assert_nothing_committed(&store);
    assert_error(&seen, ErrorKind::Server, RPC_ERR);
    assert_no_canaries(&store, &seen);
    let logged = pick!(log_events(&store), LogEvent::AcpUnknown(r) => r);
    assert!(logged.contains(&acp_unknowns::record(UnknownField, 1, &[Number])));

    let stray = acp_unknowns::record(UnknownUpdate, 2, &[String, Object]);
    let post = acp_unknowns::record(UnknownUpdate, 4, &[String, Array]);
    for (case, second_turn) in [("ext-b4-close", false), ("ext-b3-restart", true)] {
        let (env, store, _, mut session) = start_external(case, "post-turn-exit", None).await;
        let mut seen = session.turn("u1", "one").await;
        wait_post_turn(&env).await;
        if second_turn {
            seen.extend(session.turn("u2", "two").await);
        }
        let (agent, rest) = session.finish().await;
        seen.extend(rest);
        assert_no_canaries(&store, &seen);
        let turns = 1 + usize::from(second_turn);
        let deltas = pick!(&seen, AgentEvent::TextDelta { text, .. } => text.as_str());
        assert_eq!(deltas, vec!["turn ok"; turns], "{case}");
        assert_eq!(method_frames(&env, "initialize").len(), turns, "{case}");
        let updates: Vec<_> = pick!(log_events(&store), LogEvent::AcpUnknown(r) => r)
            .into_iter()
            .filter(|r| r.kind == UnknownUpdate)
            .collect();
        let mut want = vec![stray.clone(), post.clone(), stray.clone()];
        if second_turn {
            want.push(stray.clone());
        }
        assert_eq!(updates, want, "{case}");
        assert_eq!(agent.history().len(), 2 * turns, "{case}");
    }

    let gate = arm_gate(&AFTER_PROMPT_GATE, 0);
    let (env, store, _, session) = start_external("ext-b6", "answer-then-exit", None).await;
    session.send(ClientCommand::send("u1", "go")).await;
    gate.wait().await;
    wait_reaped(&env).await;
    gate.wait().await;
    let (agent, seen) = finish_turn(session).await;
    assert_completed(&seen, true);
    assert_eq!(logged_ends(&store).len(), 1);
    assert_eq!(agent.history()[1].content, [text("done before exit")]);
    let deltas = pick!(&seen, AgentEvent::TextDelta { text, .. } => text.as_str());
    assert_eq!(deltas, ["done before exit"]);
    let updates: Vec<_> = pick!(log_events(&store), LogEvent::AcpUnknown(r) => r)
        .into_iter()
        .filter(|r| r.kind == UnknownUpdate)
        .collect();
    assert_eq!(updates, [stray]);
}

#[tokio::test]
async fn external_secret_guards_and_blocked_ask_cancel_cleanly() {
    crate::session::register_secrets([
        "CANARY-acp-session-secret-0123456789".to_owned(),
        "CANARY-acp-stream-secret-0123456789".to_owned(),
    ]);
    let (_, store, _, seen) = run_one("ext-b5", "secret-session", "hi").await;
    assert_completed(&seen, true);
    assert!(pick!(log_events(&store), LogEvent::AcpSession { .. } => ()).is_empty());
    assert_no_canaries(&store, &seen);

    let late = "secret-session-late";
    let (_env, store, _, session) = start_external("ext-b5-race", late, None).await;
    crate::session::BEFORE_CHECKED_RECORD.set(Some(|| {
        crate::session::register_secrets(["CANARY-acp-session-late-0123456789".to_owned()]);
    }));
    session.send(ClientCommand::send("u1", "hi")).await;
    let (_, seen) = finish_turn(session).await;
    assert!(crate::session::BEFORE_CHECKED_RECORD.take().is_none());
    assert_completed(&seen, true);
    assert!(pick!(log_events(&store), LogEvent::AcpSession { .. } => ()).is_empty());
    assert_no_canaries(&store, &seen);
    let seqs: Vec<u64> = records(&store).into_iter().map(|r| r.seq).collect();
    let want: Vec<u64> = (0..u64::try_from(seqs.len()).unwrap()).collect();
    assert_eq!(seqs, want);

    for (case, scenario, thinking) in [
        ("ext-b7-text", "gate-secret-text", false),
        ("ext-b7-thought", "gate-secret-thought", true),
    ] {
        let (_env, _, _, mut session) = start_external(case, scenario, None).await;
        session.send(ClientCommand::send("u1", "hi")).await;
        let mut seen = session.until(is_delta).await;
        session.send(ClientCommand::Cancel).await;
        let (_, tail) = finish_turn(session).await;
        seen.extend(tail);
        assert_cancelled(&seen);
        let shown = if thinking {
            pick!(&seen, AgentEvent::ThinkingDelta { text, .. } => text.as_str()).concat()
        } else {
            pick!(&seen, AgentEvent::TextDelta { text, .. } => text.as_str()).concat()
        };
        assert_eq!(shown, "hello ", "{case}");
    }

    let (env, store, _, mut session) = start_external("ext-b8", "stall-ask", None).await;
    session.send(ClientCommand::send("u1", "hi")).await;
    session.until(is_text_delta).await;
    let pid = pid_in(&env.work().join("acp-agent.pid")).await;
    session.send(ClientCommand::Cancel).await;
    let (_, seen) = finish_turn(session).await;
    assert!(gone(pid).await);
    assert_nothing_committed(&store);
    assert_cancelled(&seen);
    assert_eq!(logged_ends(&store).len(), 1);
}

#[tokio::test]
async fn external_stop_reasons_and_empty_text_reply() {
    let max_req = StopReason::Other("max_turn_requests".into());
    for (scenario, want_stop, want_committed, want_len) in [
        ("stop-end_turn", Some(StopReason::EndTurn), true, 2),
        ("stop-max_tokens", Some(StopReason::MaxTokens), true, 2),
        ("stop-max_turn_requests", Some(max_req), true, 2),
        ("stop-refusal", Some(StopReason::Refusal), true, 2),
        ("stop-cancelled", None, false, 1),
        ("empty-text", Some(StopReason::EndTurn), false, 1),
    ] {
        let (_, store, agent, seen) = run_one(scenario, scenario, "hi").await;
        assert_eq!(agent.history().len(), want_len, "{scenario}");
        assert_eq!(agent.history()[0].content, [text("hi")], "{scenario}");
        assert_eq!(logged_ends(&store).len(), 1, "{scenario}");
        match want_stop {
            Some(reason) => assert_completed_as(&seen, reason, want_committed),
            None => assert_cancelled(&seen),
        }
    }
}

#[tokio::test]
async fn external_idle_updates_before_next_prompt_stay_tagged_never_join_reply() {
    use JsonType::*;
    use UnknownKind::*;

    let stray = acp_unknowns::record(UnknownUpdate, 2, &[String, Object]);
    let scenario = "idle-between-turns";
    for (case, slot) in [
        ("ext-b12-m7", &BEFORE_PROMPT_GATE),
        ("ext-b12-m8", &AFTER_SNAPSHOT_GATE),
    ] {
        let (env, store, _, mut session) = start_external(case, scenario, None).await;
        session.turn("u1", "one").await;
        let gate = arm_gate(slot, 2);
        session.send(ClientCommand::send("u2", "two")).await;
        gate.wait().await;
        fs::write(env.work().join("acp-idle"), "1").unwrap();
        gate.wait().await;
        let (agent, seen) = finish_turn(session).await;
        assert_completed(&seen, true);
        assert_eq!(method_frames(&env, "initialize").len(), 1, "{case}");
        let deltas = pick!(&seen, AgentEvent::TextDelta { text, .. } => text.as_str());
        assert_eq!(deltas, ["real"], "{case}");
        assert_eq!(agent.history().len(), 4, "{case}");
        assert_eq!(agent.history()[3].content, [text("real")], "{case}");
        assert_eq!(
            pick!(
                &seen,
                AgentEvent::SessionNamed { name, cost } => (name.as_deref(), cost.is_some())
            ),
            [(Some("Idle title"), false)],
            "{case}"
        );
        let logged = log_events(&store);
        assert_eq!(
            pick!(&logged, LogEvent::SessionNamed { name, .. } => name.as_deref()),
            [Some("Idle title")],
            "{case}"
        );
        let updates: Vec<_> = pick!(logged, LogEvent::AcpUnknown(r) => r)
            .into_iter()
            .filter(|r| r.kind == UnknownUpdate)
            .collect();
        assert_eq!(updates, std::slice::from_ref(&stray), "{case}");
    }
}

#[tokio::test]
async fn external_cards_render_safely_and_settle_open_cards() {
    let (env, store, agent, seen) = run_one("ext-cards", "cards", "go").await;
    assert_completed(&seen, true);
    assert_no_canaries(&store, &seen);
    assert_eq!(agent.history()[1].content, [text("before"), text("after")]);
    assert!(pick!(&seen, AgentEvent::ToolOutput { .. } => ()).is_empty());
    assert!(pick!(&seen, AgentEvent::SessionNamed { .. } => ()).is_empty());

    let frames = received(&env);
    let methods: Vec<Option<&str>> = frames.iter().map(|f| f["method"].as_str()).collect();
    assert_eq!(
        methods,
        ["initialize", "session/new", "session/prompt"].map(Some)
    );

    let reqs = pick!(
        &seen,
        AgentEvent::ToolCallRequested {
            block,
            call_id,
            tool,
            input,
            display,
            refused,
            ..
        } => (*block, call_id.as_str(), tool.as_str(), input, display, *refused)
    );
    let want_cards = [
        (1, ToolAction::Edit, Some("Edit the config")),
        (2, ToolAction::Run, None),
        (3, ToolAction::Fetch, Some("Fetch spec")),
        (4, ToolAction::Search, Some("Search the docs")),
    ];
    assert_eq!(reqs.len(), want_cards.len());
    let ids: Vec<&str> = reqs.iter().map(|r| r.1).collect();
    let unique: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    for raw in ["call-a", "call-b", "call-c", "call-d"] {
        assert!(!unique.contains(raw), "{ids:?}");
    }
    for (req, (block, action, title)) in reqs.iter().zip(want_cards) {
        assert_eq!(
            (req.0, req.2, req.3, req.5),
            (block, "acp_step", &Value::Null, false)
        );
        assert_eq!((&req.4.action, req.4.title.as_deref()), (&action, title));
    }

    let started = pick!(&seen, AgentEvent::ToolCallStarted { call_id, .. } => call_id.as_str());
    assert_eq!(started, ids);
    let step_at = seen.iter().position(is_step_end).unwrap();
    let all_fin = pick!(&seen, AgentEvent::ToolCallFinished { .. } => ());
    assert_eq!(all_fin.len(), ids.len());
    let finished = pick!(
        &seen[..step_at],
        AgentEvent::ToolCallFinished { call_id, outcome, .. } => (call_id.as_str(), outcome)
    );
    let ok = ToolOutcome::Completed {
        is_error: false,
        exit: None,
    };
    let err = ToolOutcome::Completed {
        is_error: true,
        exit: None,
    };
    let cancelled = ToolOutcome::Cancelled;
    assert_eq!(
        finished,
        [
            (ids[1], &err),
            (ids[0], &ok),
            (ids[2], &ok),
            (ids[3], &cancelled),
        ]
    );
    let todo = TodoItem {
        text: "Check status".to_owned(),
        status: TodoStatus::Pending,
        section: None,
    };
    let plans = pick!(
        &seen,
        AgentEvent::TodosUpdated { call_id, items } => (call_id.as_deref(), items.as_slice())
    );
    assert_eq!(
        plans,
        [(None, std::slice::from_ref(&todo)), (None, &[][..])]
    );

    let log = log_events(&store);
    let reqs = pick!(&log, LogEvent::ToolCallRequested { call_id, .. } => call_id.as_str());
    let starts = pick!(&log, LogEvent::ToolCallStarted { call_id, .. } => call_id.as_str());
    let fins = pick!(&log, LogEvent::ToolCallFinished { call_id, .. } => call_id.as_str());
    assert_eq!(reqs, ids);
    assert_eq!(starts, ids);
    assert_eq!(fins, [ids[1], ids[0], ids[2], ids[3]]);
    assert!(pick!(&log, LogEvent::SessionNamed { .. } => ()).is_empty());
    let unknowns = pick!(
        &log,
        LogEvent::AcpUnknown(UnknownRecord {
            kind: UnknownKind::UnknownUpdate,
            ..
        }) => ()
    );
    assert_eq!(unknowns.len(), 2);
}
