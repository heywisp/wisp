use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use wisp_protocol::context::{Category, FigureSource};
use wisp_protocol::log::{JsonType, UnknownKind, UnknownRecord};
use wisp_protocol::plugin::PluginNote;
use wisp_protocol::settings::{PROVIDER_ANTIGRAVITY, SettingChange, SettingValue, names};
use wisp_protocol::{
    CacheEffect, CompactionEngine, CompactionFailure, ExitStatus, Fact, ImageSource, ImageType,
    NOTHING_TO_COMPACT, RetryOffer, TodoStatus, ToolAction, ToolView,
};

use super::*;
use crate::acp::bridge::{NOT_LISTED, is_tools_folder};
use crate::acp::{AUTH_REQUIRED, CANCEL_LIMIT, NOT_REACHED, SLOW_START};
use crate::agent::external::{
    AFTER_PROMPT_GATE, AFTER_SNAPSHOT_GATE, BEFORE_PROMPT_GATE, CARRIED_CLOSE, CARRIED_OPEN, Gate,
};
use crate::jobs::exec::pty::TOOLS_ARG;
use crate::test_guard::{
    acp_agent, acp_received, acp_tool_calls, acp_unknowns, external_launch, gone, is_turn_end,
    pid_in, reply_timeline, text,
};

const RPC_ERR: &str = "Antigravity reported an error (code -32005).";
const EXIT_7: &str = "Antigravity stopped (exit code 7). Your next message starts it again.";
const SHORT_CANCEL: Duration = Duration::from_millis(250);
const AGY_REPLY: &str = "I'll analyze your code for potential issues. Let me examine it...";
const LONG_CALL: &str = "touch acp-started && sleep 20";
const HELD_STEP: &str = "CANARY-acp-held-0123456789abcdef";

fn external_kit(
    case: &str,
    scenario: &str,
    configure: impl FnOnce(&mut crate::acp::Launch),
) -> (Env, MemoryStore, Arc<Fake>, Kit) {
    let env = Env::new(case);
    fs::write(env.work().join("AGENTS.md"), "Answer briefly.\n").unwrap();
    fs::write(env.work().join("acp-scenario"), scenario).unwrap();
    let mut launch = external_launch(&env.work());
    configure(&mut launch);
    let fake = Fake::with(
        Knobs {
            external: Some(launch),
            ..Knobs::default()
        },
        Vec::new(),
    );
    let store = MemoryStore::default();
    let kit = kit_with(fake.clone(), &env, &store);
    (env, store, fake, kit)
}

async fn start_external_spec(
    case: &str,
    scenario: &str,
    edit: impl FnOnce(&Env, &mut kit::Spec<'_>),
    configure: impl FnOnce(&mut crate::acp::Launch),
) -> (Env, MemoryStore, Arc<Fake>, Session) {
    let (env, store, fake, kit) = external_kit(case, scenario, configure);
    let mut start = spec(kit::Start::Fresh);
    edit(&env, &mut start);
    let built = kit.build(start).await.unwrap();
    (env, store, fake, Session::start(built.agent))
}

async fn start_external_choices(
    case: &str,
    scenario: &str,
    choices: kit::Choices,
    configure: impl FnOnce(&mut crate::acp::Launch),
) -> (Env, MemoryStore, Arc<Fake>, Session) {
    start_external_spec(
        case,
        scenario,
        |_, start| start.choices = choices,
        configure,
    )
    .await
}

async fn start_external_with(
    case: &str,
    scenario: &str,
    configure: impl FnOnce(&mut crate::acp::Launch),
) -> (Env, MemoryStore, Arc<Fake>, Session) {
    start_external_choices(case, scenario, choices(), configure).await
}

async fn start_external(
    case: &str,
    scenario: &str,
    limit: Option<Duration>,
) -> (Env, MemoryStore, Arc<Fake>, Session) {
    start_external_with(case, scenario, |launch| {
        if let Some(limit) = limit {
            launch.start_limit = limit;
        }
    })
    .await
}

async fn resume_external_with(
    env: &Env,
    store: &MemoryStore,
    scenario: &str,
    flags: Vec<crate::settings::Given>,
) -> (Arc<Fake>, Agent) {
    fs::write(env.work().join("acp-scenario"), scenario).unwrap();
    let fake = Fake::with(
        Knobs {
            external: Some(external_launch(&env.work())),
            ..Knobs::default()
        },
        Vec::new(),
    );
    let mut kit = kit_with(fake.clone(), env, store);
    kit.start_layers.flags = flags;
    let (log, recovered, logged, rebuilt) = reopen_with(store, fake.clone());
    let logged = logged.unwrap();
    let built = kit
        .build(spec_resumed(log, &recovered, &logged, rebuilt))
        .await
        .unwrap();
    (fake, built.agent)
}

async fn resume_external_agent(
    env: &Env,
    store: &MemoryStore,
    scenario: &str,
) -> (Arc<Fake>, Agent) {
    resume_external_with(env, store, scenario, Vec::new()).await
}

async fn resume_external(env: &Env, store: &MemoryStore, scenario: &str) -> (Arc<Fake>, Session) {
    let (fake, agent) = resume_external_agent(env, store, scenario).await;
    (fake, Session::start(agent))
}

async fn set_setting(session: &mut Session, req: u64, name: &str, value: &str) {
    let val = SettingValue::Text(value.into());
    let change = SettingChange::named(name, val).unwrap();
    let command = ClientCommand::ChangeSettings {
        request: RequestId(req),
        changes: vec![change],
        save: false,
    };
    settle(session, req, command).await;
}

async fn settle(session: &mut Session, req: u64, command: ClientCommand) {
    session.send(command).await;
    session
        .until(|e| {
            matches!(
                e,
                AgentEvent::SettingsChanged {
                    answers: Some(RequestId(r)),
                    ..
                } if *r == req
            )
        })
        .await;
}

fn log_contains(env: &Env, needle: &str) -> bool {
    let Ok(raw) = fs::read_to_string(env.work().join("acp-received.jsonl")) else {
        return false;
    };
    raw.contains(needle)
}

type LoggedPerm = (Option<u64>, Option<String>, String, Option<String>);

fn perm(title: Option<&str>, kind: &str, option: Option<&str>) -> LoggedPerm {
    let own = |s: Option<&str>| s.map(str::to_owned);
    (Some(1), own(title), kind.to_owned(), own(option))
}

fn logged_perms(store: &MemoryStore) -> Vec<LoggedPerm> {
    pick!(
        log_events(store),
        LogEvent::AcpPermission { turn, title, kind, option } => (turn, title, kind, option)
    )
}

fn perm_reply(env: &Env, id: &str) -> Value {
    let replies: Vec<Value> = acp_received(&env.work())
        .into_iter()
        .filter(|frame| frame["id"] == id && frame.get("result").is_some())
        .collect();
    assert_eq!(replies.len(), 1, "{id}: {replies:?}");
    replies[0]["result"]["outcome"].clone()
}

fn assert_perm(env: &Env, id: &str, option_id: Option<&str>) {
    let want = match option_id {
        Some(opt) => json!({"outcome": "selected", "optionId": opt}),
        None => json!({"outcome": "cancelled"}),
    };
    assert_eq!(perm_reply(env, id), want, "{id}");
}

fn assert_no_card(seen: &[AgentEvent]) {
    assert!(pick!(seen, AgentEvent::QuestionAsked { .. } => ()).is_empty());
}

fn method_frames(env: &Env, method: &str) -> Vec<Value> {
    acp_received(&env.work())
        .into_iter()
        .filter(|frame| frame["method"] == method)
        .collect()
}

fn last_prompt(env: &Env) -> Value {
    let frames = method_frames(env, "session/prompt");
    frames.last().unwrap()["params"]["prompt"].clone()
}

fn prompt_text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn said(role: &str, text: &str) -> String {
    format!("<{role}>\n{text}\n</{role}>")
}

fn carried(turns: &[String]) -> Value {
    let text = format!("{CARRIED_OPEN}\n{}\n{CARRIED_CLOSE}", turns.join("\n"));
    prompt_text(&text)
}

fn typed(agent: &Agent, message: usize) -> Vec<ContentBlock> {
    let lead = agent.lead_blocks();
    agent.history()[message]
        .content
        .iter()
        .enumerate()
        .filter(|(block, _)| !lead.contains(&(message, *block)))
        .map(|(_, block)| block.clone())
        .collect()
}

fn turn_ends(events: &[AgentEvent]) -> Vec<&TurnOutcome> {
    pick!(events, AgentEvent::TurnEnded { outcome, .. } => outcome)
}

fn logged_ends(store: &MemoryStore) -> Vec<TurnOutcome> {
    pick!(log_events(store), LogEvent::TurnEnded { outcome, .. } => outcome)
}

fn baselines(store: &MemoryStore) -> Vec<Option<u64>> {
    pick!(log_events(store), LogEvent::TurnEnded { stats, .. } => stats.previous_prompt_tokens)
}

fn meter_estimated(agent: &Agent) -> bool {
    let AgentEvent::ContextChanged { used_estimated, .. } = agent.context_figures() else {
        unreachable!()
    };
    used_estimated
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
    assert_error_offer(events, want_kind, want_msg, false);
}

fn assert_error_offer(
    events: &[AgentEvent],
    want_kind: ErrorKind,
    want_msg: &str,
    want_switch: bool,
) {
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
                offer: Some(RetryOffer {
                    retry: true,
                    switch,
                    ..
                }),
                ..
            } if *kind == want_kind && message == want_msg && *switch == want_switch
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

    let reply = AGY_REPLY;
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
    assert!(pick!(&seen, AgentEvent::AttachmentsWithdrawn { .. } => ()).is_empty());

    assert_completed(&seen, true);
    assert_eq!(logged_ends(&store).len(), 1);

    let history = agent.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, Role::User);
    let first = typed(&agent, 0);
    assert_eq!(first.len(), 2);
    let ContentBlock::Image {
        source: ImageSource::Base64 { media_type, data },
    } = &first[0]
    else {
        panic!("expected image block: {:?}", first);
    };
    let data: &str = data;
    assert_eq!(*media_type, ImageType::Png);
    assert!(!data.is_empty());
    assert_eq!(first[1], text("describe this"));
    assert_eq!(history[1].role, Role::Assistant);
    assert_eq!(history[1].content, [text(reply)]);

    let prompts = method_frames(&env, "session/prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0]["params"]["prompt"],
        json!([
            {"type": "image", "data": data, "mimeType": media_type.as_str()},
            {"type": "text", "text": "describe this"},
        ])
    );

    let logged = log_events(&store);
    assert_eq!(
        pick!(&logged, LogEvent::AcpSession { session_id } => session_id.as_str()),
        ["sess_abc123def456"]
    );
    assert!(pick!(&logged, LogEvent::AttachmentsWithdrawn { .. } => ()).is_empty());
    let updates = pick!(
        &logged,
        LogEvent::AcpUnknown(UnknownRecord {
            kind: UnknownKind::UnknownUpdate,
            ..
        }) => ()
    );
    assert!(updates.is_empty());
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
            EXIT_7,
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
    let (env, store, fake, mut session) = start_external_with("ext-esc", "gate-prompt", |l| {
        l.cancel_limit = SHORT_CANCEL;
    })
    .await;
    session.send(ClientCommand::send("u1", "first")).await;
    session.until(is_text_delta).await;
    let pid1 = pid_in(&env.work().join("acp-agent.pid")).await;
    let esc_at = std::time::Instant::now();
    session.send(ClientCommand::Cancel).await;
    let cancelled = session.until(is_turn_end).await;

    let waited = esc_at.elapsed();
    assert!(waited >= SHORT_CANCEL / 2, "{waited:?}");
    assert!(waited < CANCEL_LIMIT, "{waited:?}");
    assert!(gone(pid1).await);
    assert_nothing_committed(&store);
    assert_cancelled(&cancelled);
    assert_eq!(method_frames(&env, "session/cancel").len(), 1);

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
    assert_eq!(typed(&agent, 2), [text("typed during turn")]);
    assert_eq!(typed(&agent, 3), [text("in flight")]);
    let (_, _, _, rebuilt) = reopen_with(&store, fake);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
    assert_eq!(method_frames(&env, "initialize").len(), 2);
    let loads = method_frames(&env, "session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], "sess_abc123def456");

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
    let step_image = acp_unknowns::record(UnknownKind::UnknownContent, 3, &[JsonType::String]);
    let expected: Vec<UnknownRecord> = acp_unknowns::unknown_and_method(None, Some(step_image))
        .into_iter()
        .map(|(method, mut record)| {
            record.method = method.map(str::to_owned);
            record
        })
        .collect();
    assert_eq!(unknowns, expected);
    let cards = pick!(&seen, AgentEvent::ToolCallRequested { display, .. } => display);
    assert_eq!(cards.len(), 1);
    assert_eq!((cards[0].target.as_str(), &cards[0].view), ("", &None));
    let sent = pick!(&seen, AgentEvent::ToolCallFinished { output, .. } => output.bytes);
    assert_eq!(sent, [0]);

    let (env, store, _, seen) = run_one("ext-perm", "permissions", "run").await;
    assert_no_card(&seen);
    assert_completed(&seen, false);
    for id in ["ask-1", "ask-2"] {
        assert_perm(&env, id, Some("allow-once"));
    }
    let want = perm(None, "allow_once", Some("Allow once"));
    assert_eq!(logged_perms(&store), [want.clone(), want]);
}

#[tokio::test]
async fn external_followup_survives_esc_error_and_startup_to_run_next_turn() {
    for (case, scenario, err_case, reload) in [
        ("ext-b2-esc", "gate-prompt", false, false),
        ("ext-b2-err", "prompt-rpc-error", true, false),
        ("ext-b2-err-reload", "prompt-rpc-error", true, true),
    ] {
        let (env, store, _, mut session) = start_external_spec(
            case,
            scenario,
            |env, _| {
                if err_case {
                    let work = env.work();
                    fs::write(work.join("AGENTS.md"), "@NOTES.md\n").unwrap();
                    fs::write(work.join("NOTES.md"), "Keep it brief.\n").unwrap();
                }
            },
            |l| l.cancel_limit = SHORT_CANCEL,
        )
        .await;
        let gate = |name| fs::write(env.work().join(name), "1").unwrap();
        if err_case {
            gate("acp-gate");
        }
        session.send(ClientCommand::send("u1", "first")).await;
        session.until(is_text_delta).await;
        if !reload {
            session.send(ClientCommand::send("u2", "follow")).await;
            session.until(accepted_id("u2")).await;
        }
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
        let (agent, next) = if reload {
            session.finish().await;
            assert_nothing_committed(&store);
            let (_, session) = resume_external(&env, &store, "hello").await;
            session.send(ClientCommand::send("u2", "follow")).await;
            let result = finish_turn(session).await;
            assert_eq!(method_frames(&env, "session/load").len(), 1);
            result
        } else {
            assert_held(&first, "u2");
            session.send(ClientCommand::Release).await;
            finish_turn(session).await
        };
        assert_completed(&next, true);
        if err_case {
            let prompts = method_frames(&env, "session/prompt");
            assert_eq!(method_frames(&env, "session/new").len(), 1);
            assert_eq!(prompts.len(), 2);
            let first_prompt = &prompts[0]["params"]["prompt"];
            let sent = first_prompt[0]["text"].as_str().unwrap();
            assert!(sent.contains("Keep it brief."), "{sent}");
            assert_eq!(last_prompt(&env), json!([prompt_text("follow")]));
        }
        assert_eq!(typed(&agent, 0), [text("follow")], "{case}");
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
    assert_eq!(typed(&agent, 2), [text("during")]);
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
            want.push(UnknownRecord {
                replay: true,
                ..stray.clone()
            });
            want.push(UnknownRecord {
                replay: true,
                ..post.clone()
            });
            let loads = method_frames(&env, "session/load");
            assert_eq!(loads.len(), 1);
            assert_eq!(loads[0]["params"]["mcpServers"][0]["name"], "wisp");
        }
        assert_eq!(updates, want, "{case}");
        assert_eq!(agent.history().len(), 2 * turns, "{case}");
        let tools = agent.wisp_dirs.iter().filter(|dir| is_tools_folder(dir));
        assert_eq!(tools.count(), 1, "{case}");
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

    for (case, first_id, stale) in [
        ("ext-b1-key", "sk-ant-CANARY0123456789abcdefghijklmn", false),
        ("ext-b1-stale", "sess_in_session_held_0123456789a", true),
    ] {
        let (env, store, _, mut session) = start_external(case, "post-turn-exit", None).await;
        fs::write(env.work().join("acp-session-id"), first_id).unwrap();
        let mut seen = session.turn("u1", "hi").await;
        assert_completed(&seen, true);
        let ids = pick!(log_events(&store), LogEvent::AcpSession { .. } => ());
        assert_eq!(ids.len(), usize::from(stale), "{case}");
        if stale {
            crate::session::register_secrets([first_id.to_owned()]);
        }
        wait_post_turn(&env).await;
        fs::remove_file(env.work().join("acp-session-id")).unwrap();
        let second = session.turn("u2", "next").await;
        let adapted = pick!(&second, AgentEvent::HistoryAdapted { .. } => ());
        assert!(adapted.is_empty(), "{case}");
        let earlier = [said("user", "hi"), said("assistant", "turn ok")];
        let want = json!([carried(&earlier), prompt_text("next")]);
        assert_eq!(last_prompt(&env), want, "{case}");
        seen.extend(second);
        seen.extend(session.finish().await.1);
        assert_no_canaries(&store, &seen);
        let frames = acp_received(&env.work());
        let second_start = frames
            .iter()
            .rposition(|f| f["method"] == "initialize")
            .unwrap();
        assert!(second_start > 0, "{case}");
        let after_restart = serde_json::to_string(&frames[second_start..]).unwrap();
        assert!(!after_restart.contains(first_id), "{case}");
        assert!(method_frames(&env, "session/load").is_empty(), "{case}");
        assert!(method_frames(&env, "session/resume").is_empty(), "{case}");
        assert_eq!(method_frames(&env, "session/new").len(), 2, "{case}");
    }

    let (env, store, _, mut session) = start_external("ext-b1-replace", "hello", None).await;
    let mut seen = session.turn("u1", "one").await;
    seen.extend(session.finish().await.1);
    let logged_a = pick!(log_events(&store), LogEvent::AcpSession { session_id } => session_id);
    assert_eq!(logged_a.len(), 1);
    let id_a = logged_a[0].clone();
    let prompts_before = method_frames(&env, "session/prompt").len();
    let before_log = log_events(&store);
    let inputs_before = pick!(&before_log, LogEvent::InputCommitted { .. } => ()).len();
    let msgs_before = pick!(&before_log, LogEvent::MessageCommitted { .. } => ()).len();

    let bad_id = "sk-ant-CANARY0123456789abcdefghijklmn";
    fs::write(env.work().join("acp-session-id"), bad_id).unwrap();
    let (_, mut session) = resume_external(&env, &store, "neither").await;
    let malformed = "Antigravity sent a reply Wisp couldn't read.";
    for id in ["u2", "u3"] {
        session.send(ClientCommand::send(id, "blocked")).await;
        let attempt = session.until(is_turn_end).await;
        assert_error(&attempt, ErrorKind::InvalidResponse, malformed);
        assert!(pick!(&attempt, AgentEvent::HistoryAdapted { .. } => ()).is_empty());
        seen.extend(attempt);
    }
    seen.extend(session.finish().await.1);
    assert_eq!(method_frames(&env, "session/prompt").len(), prompts_before);
    let after_log = log_events(&store);
    assert_eq!(
        pick!(&after_log, LogEvent::InputCommitted { .. } => ()).len(),
        inputs_before
    );
    assert_eq!(
        pick!(&after_log, LogEvent::MessageCommitted { .. } => ()).len(),
        msgs_before
    );
    assert_eq!(
        pick!(&after_log, LogEvent::AcpSession { session_id } => session_id.as_str()),
        [id_a.as_str()]
    );

    fs::remove_file(env.work().join("acp-session-id")).unwrap();
    let (_, mut session) = resume_external(&env, &store, "load").await;
    let recovered = session.turn("u4", "recovered").await;
    assert_completed(&recovered, false);
    seen.extend(recovered);
    seen.extend(session.finish().await.1);
    let loads = method_frames(&env, "session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], id_a);
    let final_ids = pick!(log_events(&store), LogEvent::AcpSession { session_id } => session_id);
    assert_eq!(final_ids, [id_a]);
    assert_no_canaries(&store, &seen);

    for (case, scenario, thinking) in [
        ("ext-b7-text", "gate-secret-text", false),
        ("ext-b7-thought", "gate-secret-thought", true),
    ] {
        let (_env, _, _, mut session) = start_external_with(case, scenario, |l| {
            l.cancel_limit = SHORT_CANCEL;
        })
        .await;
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

    let (env, store, _, mut session) = start_external_with("ext-b8", "stall-ask", |l| {
        l.cancel_limit = SHORT_CANCEL;
    })
    .await;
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
        assert_eq!(typed(&agent, 0), [text("hi")], "{scenario}");
        assert_eq!(logged_ends(&store).len(), 1, "{scenario}");
        match want_stop {
            Some(reason) => assert_completed_as(&seen, reason, want_committed),
            None => assert_cancelled(&seen),
        }
    }
}

#[tokio::test]
async fn external_turn_counts_the_tokens_agy_reports_with_no_cost() {
    let billing = wisp_protocol::Billing::AntigravityPlan;
    let want = Usage {
        input_tokens: 2102,
        output_tokens: 120,
        cache_read_input_tokens: 7118,
        reasoning_tokens: 85,
        billing,
        ..Usage::default()
    };
    for (scenario, completes) in [("usage", true), ("usage-cancelled", false)] {
        let (_env, store, fake, session) = start_external(scenario, scenario, None).await;
        fake.knobs(|k| k.billing = Some(billing));
        session.send(ClientCommand::send("u1", "hi")).await;
        let (_, seen) = finish_turn(session).await;
        let shown = pick!(
            &seen,
            AgentEvent::StepEnded { usage, lower_bound, .. } => (*usage, *lower_bound)
        );
        assert_eq!(shown, [(Some(want), true)], "{scenario}");
        let logged = pick!(
            log_events(&store),
            LogEvent::StepEnded { usage, lower_bound, prompt_tokens, used, first_pass, .. } =>
                (usage, lower_bound, prompt_tokens, used, first_pass)
        );
        assert_eq!(logged, [(Some(want), true, None, None, None)], "{scenario}");
        let ended = logged_ends(&store);
        let ends: Vec<&TurnOutcome> = turn_ends(&seen).into_iter().chain(&ended).collect();
        assert_eq!(ends.len(), 2, "{scenario}");
        for outcome in ends {
            let stopped = matches!(outcome, TurnOutcome::Cancelled { .. });
            assert_eq!((completed(outcome), stopped), (completes, !completes));
            assert_eq!(outcome.usage(), Some(&want), "{outcome:?}");
            assert!(outcome.cost().is_none(), "{outcome:?}");
        }
    }
}

#[tokio::test]
async fn external_usage_has_no_earlier_request_after_a_switch_or_a_resume() {
    use crate::agent::testing::{B, done};

    let steps = vec![done(&[B::Text("on work")])];
    let (env, store, agy, ordinary, agent) =
        agy_beside_ordinary("ext-usage-switch", "usage", steps, "work").await;
    let mut session = Session::start(agent);
    assert_work(&session.turn("u1", "one").await);
    settle(&mut session, 1, to_agy(1)).await;
    session.turn("u2", "two").await;
    session.finish().await;
    assert_eq!(baselines(&store), [None, None]);
    let resumed = resume_beside(&env, &store, &agy, &ordinary, Some("work")).await;
    assert_eq!(resumed.endpoint_name(), "work");
    assert!(meter_estimated(&resumed));
    let rows = resumed.categories(resumed.history().len(), true);
    let replies = rows.iter().find(|r| r.category == Category::Replies);
    assert_eq!(replies.unwrap().source, FigureSource::Estimated);

    let (env, store, _, mut session) = start_external("ext-usage-resume", "usage", None).await;
    session.turn("u1", "one").await;
    session.finish().await;
    let (_, agent) = resume_external_agent(&env, &store, "usage").await;
    assert!(meter_estimated(&agent));
    let mut session = Session::start(agent);
    session.turn("u2", "two").await;
    session.turn("u3", "three").await;
    session.finish().await;
    assert_eq!(baselines(&store), [None, None, None]);
}

#[tokio::test]
async fn antigravity_gets_the_chats_instructions_once_per_session() {
    fn edit(env: &Env, start: &mut kit::Spec<'_>) {
        let work = env.work();
        fs::write(work.join("AGENTS.md"), "Answer briefly.\n@NOTES.md\n").unwrap();
        fs::write(work.join("NOTES.md"), format!("Notes {HELD_STEP}\n")).unwrap();
        let brain = env.root.join("config/BRAIN.md");
        fs::create_dir_all(env.root.join("config")).unwrap();
        fs::write(&brain, "Teach gently.\n").unwrap();
        start.preset = Some(kit::PresetSource {
            package: false,
            preset: "brain".into(),
            path: brain,
        });
    }

    let (env, store, _, mut session) =
        start_external_spec("ext-instructions", "compact", edit, |_| {}).await;
    crate::session::register_secrets([HELD_STEP.to_owned()]);

    session.turn("u1", "one").await;
    let first = last_prompt(&env);
    let blocks = first.as_array().unwrap();
    assert_eq!(blocks.len(), 2, "{first}");
    assert_eq!(blocks[0]["type"], "text");
    let body = blocks[0]["text"].as_str().unwrap();
    assert!(body.contains("Teach gently."), "{body}");
    assert!(
        body.contains("name=\"NOTES.md\" imported_by=\"AGENTS.md\""),
        "{body}"
    );
    assert!(!body.contains("Answer briefly."), "{body}");
    assert!(!body.contains(HELD_STEP), "{body}");
    assert_eq!(blocks[1], prompt_text("one"));

    session.turn("u2", "two").await;
    assert_eq!(last_prompt(&env), json!([prompt_text("two")]));

    let compacted = session.compacting(None, 1).await;
    assert!(
        matches!(compacted.last(), Some(AgentEvent::Compacted { .. })),
        "{compacted:?}"
    );
    session.turn("u3", "three").await;
    let want = json!([blocks[0], prompt_text("three")]);
    assert_eq!(last_prompt(&env), want);

    session.finish().await;
    fs::write(env.work().join("NOTES.md"), "Edited after opening.\n").unwrap();

    let (_, mut session) = resume_external(&env, &store, "compact").await;
    session.turn("u4", "four").await;
    assert_eq!(last_prompt(&env), json!([prompt_text("four")]));
    let compacted = session.compacting(None, 1).await;
    assert!(
        matches!(compacted.last(), Some(AgentEvent::Compacted { .. })),
        "{compacted:?}"
    );
    session.turn("u5", "five").await;
    let fifth = last_prompt(&env);
    let body = fifth[0]["text"].as_str().unwrap();
    assert!(!body.contains("Edited after opening."), "{body}");
    let want = json!([blocks[0], prompt_text("five")]);
    assert_eq!(fifth, want);
    session.finish().await;

    fs::write(env.work().join("acp-session-id"), "sess_fresh_1").unwrap();
    let (_, mut session) = resume_external(&env, &store, "load-missing").await;
    session.turn("u6", "six").await;
    let sixth = last_prompt(&env);
    let body = sixth[0]["text"].as_str().unwrap();
    assert_eq!(sixth.as_array().unwrap().len(), 3, "{sixth}");
    assert!(!body.contains("Edited after opening."), "{body}");
    assert_eq!(sixth[0], blocks[0]);
    assert_eq!(sixth[2], prompt_text("six"));
    session.finish().await;
}

fn failed_compactions(seen: &[AgentEvent]) -> Vec<(Option<CompactionEngine>, CompactionFailure)> {
    pick!(seen, AgentEvent::CompactionFailed { engine, kind, .. } => (*engine, kind.clone()))
}

#[tokio::test]
async fn external_compact_asks_agy_and_leaves_history_and_meter_alone() {
    use crate::agent::testing::{B, done};

    let steps = vec![done(&[B::Text("on work")])];
    let (env, store, agy, ordinary, agent) =
        agy_beside_ordinary("ext-compact", "compact", steps, "work").await;
    let mut session = Session::start(agent);
    assert_work(&session.turn("u1", "one").await);
    session.finish().await;
    let on_agy = resume_beside(&env, &store, &agy, &ordinary, Some("antigravity")).await;
    assert_eq!(on_agy.endpoint_name(), "antigravity");
    let mut session = Session::start(on_agy);
    let held = session.compacting(None, 2).await;
    let kinds = pick!(&held, AgentEvent::Rejected { kind, .. } => kind.clone());
    assert_eq!(kinds, [Some(RejectKind::NothingToCompact)]);
    assert!(!env.work().join("acp-agent.pid").exists());

    assert_completed(&session.turn("u2", "two").await, true);
    let mut seen = session.compacting(Some("keep the CANARY plan"), 3).await;
    let meter = session
        .until(|e| matches!(e, AgentEvent::ContextChanged { .. }))
        .await;
    assert_eq!(last_prompt(&env), json!([prompt_text("/compact")]));
    let compacted = pick!(
        &seen,
        AgentEvent::Compacted { engine, before, after, usage, cost: None, summary: None, .. } =>
            (*engine, *before, *after, usage.map(|u| (u.input_tokens, u.output_tokens)))
    );
    assert_eq!(
        compacted,
        [(CompactionEngine::Native, 53_000, 0, Some((2446, 334)))]
    );
    let used = pick!(&meter, AgentEvent::ContextChanged { used, .. } => *used);
    assert_eq!(used, [53_000]);
    seen.extend(meter);
    let shown = |e: &AgentEvent| is_delta(e) || is_step_end(e) || is_turn_end(e);
    assert!(!seen.iter().any(shown), "{seen:?}");
    let three = session.turn("u3", "three").await;
    assert_eq!(last_prompt(&env), json!([prompt_text("three")]));
    let step = three.iter().position(is_step_end).unwrap();
    let used = pick!(&three[..step], AgentEvent::ContextChanged { used, .. } => *used);
    assert_eq!(used, [53_000]);
    let (agent, rest) = session.finish().await;
    seen.extend(rest);
    assert_eq!(agent.history().len(), 6);
    assert!(pick!(log_events(&store), LogEvent::ContextCompacted { .. } => ()).is_empty());

    let resumed = resume_beside(&env, &store, &agy, &ordinary, None).await;
    let mut session = Session::start(resumed);
    let again = session.compacting(None, 4).await;
    assert!(
        matches!(again.last(), Some(AgentEvent::Compacted { .. })),
        "{again:?}"
    );
    assert_eq!(method_frames(&env, "session/load").len(), 1);
    assert_eq!(last_prompt(&env), json!([prompt_text("/compact")]));
    seen.extend(again);
    seen.extend(session.finish().await.1);
    assert_no_canaries(&store, &seen);
}

#[tokio::test]
async fn external_compact_esc_errors_and_a_lost_session_end_like_any_compaction() {
    let native = Some(CompactionEngine::Native);
    let (env, store, _, mut session) = start_external("compact-esc", "compact-esc", None).await;
    session.turn("u1", "one").await;
    session
        .send(ClientCommand::Compact {
            focus: None,
            request: RequestId(1),
        })
        .await;
    assert!(until(|| method_frames(&env, "session/prompt").len() == 2).await);
    session.send(ClientCommand::Cancel).await;
    let mut seen = session
        .until(|e| matches!(e, AgentEvent::CompactionFailed { .. }))
        .await;
    assert_eq!(
        failed_compactions(&seen),
        [(native, CompactionFailure::Cancelled)]
    );
    assert_eq!(method_frames(&env, "session/cancel").len(), 1);
    seen.extend(session.turn("u2", "two").await);
    assert_eq!(last_prompt(&env), json!([prompt_text("two")]));
    let gate = arm_gate(&BEFORE_PROMPT_GATE, 0);
    session
        .send(ClientCommand::Compact {
            focus: None,
            request: RequestId(2),
        })
        .await;
    gate.wait().await;
    session.send(ClientCommand::Cancel).await;
    gate.wait().await;
    let stopped = session
        .until(|e| matches!(e, AgentEvent::CompactionFailed { .. }))
        .await;
    assert_eq!(
        failed_compactions(&stopped),
        [(native, CompactionFailure::Cancelled)]
    );
    assert_eq!(method_frames(&env, "session/prompt").len(), 3);
    seen.extend(stopped);
    let (agent, rest) = session.finish().await;
    seen.extend(rest);
    assert_eq!(agent.history().len(), 4);
    assert_no_canaries(&store, &seen);

    let server = CompactionFailure::Error(ErrorKind::Server);
    let refusal = CompactionFailure::NoSummary {
        stop_reason: StopReason::Refusal,
    };
    for (scenario, kind) in [("compact-error", server), ("compact-refusal", refusal)] {
        let (_env, store, _, mut session) = start_external(scenario, scenario, None).await;
        session.turn("u1", "one").await;
        let mut seen = session.compacting(None, 2).await;
        assert_eq!(failed_compactions(&seen), [(native, kind)], "{scenario}");
        seen.extend(session.finish().await.1);
        assert_no_canaries(&store, &seen);
    }

    let (env, store, _, mut session) = start_external("compact-lost", "hello", None).await;
    session.turn("u1", "one").await;
    session.finish().await;
    let (_, mut session) = resume_external(&env, &store, "load-missing").await;
    let mut seen = session.compacting(None, 1).await;
    let lost = CompactionFailure::Other(NOTHING_TO_COMPACT.to_owned());
    assert_eq!(failed_compactions(&seen), [(native, lost)]);
    assert_eq!(method_frames(&env, "session/prompt").len(), 1);
    seen.extend(session.finish().await.1);
    assert_no_canaries(&store, &seen);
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
        assert_eq!(typed(&agent, 3), [text("real")], "{case}");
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
    crate::session::register_secrets([HELD_STEP.to_owned()]);
    let (env, store, agent, seen) = run_one("ext-cards", "cards", "go").await;
    assert_completed(&seen, true);
    assert_no_canaries(&store, &seen);
    assert_eq!(typed(&agent, 1), [text("before"), text("after")]);
    assert!(pick!(&seen, AgentEvent::ToolOutput { .. } => ()).is_empty());
    assert!(pick!(&seen, AgentEvent::SessionNamed { .. } => ()).is_empty());

    let frames = acp_received(&env.work());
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
    let cmd = "cargo clippy --workspace";
    let clippy = json!({"command": cmd});
    let printf = json!({"command": "printf ok"});
    let note = json!({"command": "printf note"});
    let null = Value::Null;
    let want_cards = [
        (1, ToolAction::Run, cmd, None, &clippy),
        (2, ToolAction::Edit, "src/a.rs", None, &null),
        (3, ToolAction::Run, "printf ok", None, &printf),
        (4, ToolAction::Read, "build.log", None, &null),
        (5, ToolAction::Run, "", Some("Echo hi"), &null),
        (6, ToolAction::Fetch, "", Some("Fetch spec"), &null),
        (7, ToolAction::Edit, "", Some("Edit two files"), &null),
        (8, ToolAction::Edit, "old.rs", None, &null),
        (9, ToolAction::Edit, "src/m.rs", None, &null),
        (10, ToolAction::Run, "printf note", None, &note),
        (11, ToolAction::Read, "", None, &null),
        (12, ToolAction::Search, "", Some("Search the docs"), &null),
        (14, ToolAction::Edit, "src/b.rs", None, &null),
    ];
    assert_eq!(reqs.len(), want_cards.len());
    let ids: Vec<&str> = reqs.iter().map(|r| r.1).collect();
    let unique: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    for raw in ["call-a", "call-b", "call-c", "call-d"] {
        assert!(!unique.contains(raw), "{ids:?}");
    }
    for (req, (block, action, target, title, input)) in reqs.iter().zip(want_cards) {
        assert_eq!(
            (req.0, req.2, req.3, req.5),
            (block, "acp_step", input, false)
        );
        let card = &req.4;
        let shown = (&card.action, card.target.as_str(), card.title.as_deref());
        assert_eq!(shown, (&action, target, title));
    }
    let Some(ToolView::Diff { files, .. }) = &reqs[1].4.view else {
        unreachable!()
    };
    let [file] = files.as_slice() else {
        unreachable!()
    };
    assert_eq!(
        (file.path.as_deref(), file.added, file.removed),
        (Some("src/a.rs"), 1, 1)
    );
    assert!(file.hunks.contains("-x = [redacted]"), "{}", file.hunks);
    let Some(ToolView::Diff { files, .. }) = &reqs[6].4.view else {
        unreachable!()
    };
    let paths: Vec<_> = files.iter().map(|f| f.path.as_deref()).collect();
    assert_eq!(paths, [None, Some("src/c.rs")]);

    let started = pick!(&seen, AgentEvent::ToolCallStarted { call_id, .. } => call_id.as_str());
    assert_eq!(started, ids);
    let work = "~/work";
    let cwds = pick!(&seen, AgentEvent::ToolCallStarted { cwd, .. } => cwd.as_str());
    let want_cwds = [
        work, work, work, work, "", "", work, work, work, work, work, "", work,
    ];
    assert_eq!(cwds, want_cwds);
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
    let exit_0 = ToolOutcome::Completed {
        is_error: false,
        exit: Some(ExitStatus::Code { code: 0 }),
    };
    let exit_101 = ToolOutcome::Completed {
        is_error: false,
        exit: Some(ExitStatus::Code { code: 101 }),
    };
    let cancelled = ToolOutcome::Cancelled;
    let outcomes = [
        &exit_101, &ok, &ok, &ok, &ok, &ok, &ok, &ok, &ok, &exit_0, &ok, &cancelled, &cancelled,
    ];
    let want_fins: Vec<_> = ids.iter().copied().zip(outcomes).collect();
    assert_eq!(finished, want_fins);
    let tails = pick!(&seen, AgentEvent::ToolCallFinished { output, .. } => output.tail.as_str());
    let error = "Command exited with code 101.\n\nCommand output:\nerror: one\nerror: [redacted]";
    let unbadged = "Command exited with code 0.\n\nCommand output:\nok";
    let lines = "Command exited with code 0.\n\nCommand output:\nline 1";
    let later = "first\nCommand exited with code 0.\n\nCommand output:\ninner";
    let want_tails = [
        error, "", unbadged, lines, "", "page", "", "", "", later, "", "found", "",
    ];
    assert_eq!(tails, want_tails);
    let facts = pick!(&seen, AgentEvent::ToolCallFinished { facts, .. } => facts.as_slice());
    let exit = [Fact::Exit { code: 101 }];
    let exit_ok = [Fact::Exit { code: 0 }];
    let stat = |added, removed| [Fact::Diffstat { added, removed }];
    let (one, two, gone) = (stat(1, 1), stat(2, 2), stat(0, 2));
    let want_facts: [&[Fact]; 13] = [
        &exit,
        &one,
        &[],
        &[],
        &[],
        &[],
        &two,
        &gone,
        &[],
        &exit_ok,
        &[],
        &[],
        &[],
    ];
    assert_eq!(facts, want_facts);
    let problems = pick!(
        &seen,
        AgentEvent::ToolCallFinished { output, .. } => &output.file_problem
    );
    assert!(problems.iter().all(|p| p.is_none()), "{problems:?}");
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
    let logged = pick!(
        &log,
        LogEvent::ToolCallRequested { call_id, input, display, .. } =>
            (call_id.as_str(), input, display)
    );
    let shown: Vec<_> = reqs.iter().map(|r| (r.1, r.3, r.4)).collect();
    assert_eq!(logged, shown);
    let starts = pick!(
        &log,
        LogEvent::ToolCallStarted { call_id, cwd, .. } => (call_id.as_str(), cwd.as_str())
    );
    let want_starts: Vec<_> = ids.iter().copied().zip(cwds).collect();
    assert_eq!(starts, want_starts);
    let fins = pick!(
        &log,
        LogEvent::ToolCallFinished { call_id, outcome, output, facts, .. } =>
            (call_id.as_str(), outcome, output, facts)
    );
    let ends = pick!(
        &seen,
        AgentEvent::ToolCallFinished { call_id, outcome, output, facts, .. } =>
            (call_id.as_str(), outcome, output, facts)
    );
    assert_eq!(fins, ends);
    assert!(pick!(&log, LogEvent::SessionNamed { .. } => ()).is_empty());
    let unknowns = pick!(
        &log,
        LogEvent::AcpUnknown(UnknownRecord {
            kind: UnknownKind::UnknownUpdate,
            ..
        }) => ()
    );
    assert_eq!(unknowns.len(), 2);

    let positions = pick!(
        &log,
        LogEvent::MessageCommitted { positions: Some(pos), .. } => (pos.step, pos.blocks.as_slice())
    );
    assert_eq!(positions, [(1, &[0, 13][..])]);
    let card_records = records(&store);
    let replayed = crate::resume::transcript(&card_records, &Toolbox::default(), None);
    assert_eq!(reply_timeline(&replayed), reply_timeline(&seen));

    let legacy_jsonl: String = card_records
        .iter()
        .map(|r| {
            let mut v = serde_json::to_value(r).unwrap();
            if v["type"] == "message_committed" {
                v.as_object_mut().unwrap().remove("positions");
            }
            format!("{v}\n")
        })
        .collect();
    let legacy_records: Vec<LogRecord> = crate::session::read_lines(legacy_jsonl.as_bytes())
        .lines
        .into_iter()
        .map(|l| match l {
            crate::session::Line::Record(r) => *r,
            other => panic!("unexpected line: {other:?}"),
        })
        .collect();
    assert_eq!(legacy_records.len(), card_records.len());
    assert!(legacy_records.iter().all(|r| {
        !matches!(
            &r.event,
            LogEvent::MessageCommitted {
                positions: Some(_),
                ..
            }
        )
    }));
    let rebuilt = |r: &[LogRecord]| rebuild_checked(&store, r, None).unwrap().unwrap().messages;
    assert_eq!(rebuilt(&legacy_records), rebuilt(&card_records));
    assert_eq!(rebuilt(&legacy_records), *agent.history());
    let legacy_replayed = crate::resume::transcript(&legacy_records, &Toolbox::default(), None);
    let legacy_tl = reply_timeline(&legacy_replayed);
    assert_eq!(legacy_tl.len(), 15, "{legacy_tl:?}");
    assert_eq!(&legacy_tl[13..], ["text:0:before", "text:1:after"]);
}

#[tokio::test]
async fn external_reply_resumes_with_the_same_rendered_rows_as_live() {
    use wisp_render::markdown::{Layout, Renderer};
    use wisp_render::text::spans_text;
    use wisp_render::theme::glyphs::GlyphSet;
    use wisp_render::transcript::{Config, Detail, Transcript};

    let (env, store, _, session) = start_external("ext-cards-mix", "wisp-tools", None).await;
    let before = "First placeholder fragment before the native read card, wrapping at 40 cols.";
    let middle = "Middle placeholder fragment between the native and bridged bash cards.";
    let after = "Final placeholder fragment after both cards: ";
    let chunk = |s: &str| {
        json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": s},
        }})
    };
    let native = json!({"update": {
        "sessionUpdate": "tool_call", "toolCallId": "nat-1", "title": "Read app",
        "kind": "read", "status": "completed",
        "locations": [{"path": env.work().join("src/app.rs").display().to_string()}],
    }});
    acp_tool_calls(
        &env.work(),
        &[
            chunk(before),
            native,
            chunk(middle),
            bash("printf ok"),
            chunk(after),
        ],
    );
    session.send(ClientCommand::send("u1", "mix")).await;
    let (_, live) = finish_turn(session).await;
    let toolbox = started(Tools::Default).toolbox;
    let resumed = crate::resume::transcript(&records(&store), &toolbox, None);
    let render = |events: &[AgentEvent], width| {
        let mut t = Transcript::new(Config {
            provider: "Antigravity".to_owned(),
            cache_ttl: CacheTtl::OneHour,
            logging: true,
        });
        events.iter().for_each(|e| t.apply(e, Duration::ZERO));
        let layout = Layout::new(width, GlyphSet::Unicode);
        t.rows(&Renderer::new(layout), Detail::Scrollback)
    };
    for width in [40, 80, 120] {
        let (live_rows, resumed_rows) = (render(&live, width), render(&resumed, width));
        assert_eq!(resumed_rows, live_rows, "width {width}");
        let text = resumed_rows
            .iter()
            .map(|r| spans_text(&r.spans))
            .collect::<Vec<_>>()
            .join("\n");
        let at = [
            text.find("First placeholder fragment"),
            text.find("src/app.rs"),
            text.find("Middle placeholder fragment"),
            text.find("printf ok"),
            text.find("Final placeholder fragment"),
        ];
        assert!(
            at.iter().all(Option::is_some) && at.windows(2).all(|w| w[0] < w[1]),
            "width {width}:\n{text}"
        );
    }
}

#[tokio::test]
async fn external_permissions_auto_allow_prefer_once_and_refuse_without_allow() {
    let (env, store, _, seen) = run_one("ext-perm-once", "perm-ask", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    assert!(pick!(&seen, AgentEvent::PluginsChanged { .. } => ()).is_empty());
    assert_perm(&env, "perm-1", Some("allow-once"));
    let want = perm(Some("Run cargo test"), "allow_once", Some("Allow once"));
    assert_eq!(logged_perms(&store), [want]);

    let (env, store, _, seen) = run_one("ext-perm-always", "perm-allow-always", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    assert!(pick!(&seen, AgentEvent::PluginsChanged { .. } => ()).is_empty());
    assert_perm(&env, "always-1", Some("allow-always"));
    let want = perm(Some("Run build"), "allow_always", Some("Always allow"));
    assert_eq!(logged_perms(&store), [want]);

    let (env, store, _, seen) = run_one("ext-perm-no-allow", "perm-no-allow", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    for id in ["no-allow-1", "no-allow-2"] {
        assert_perm(&env, id, None);
    }
    assert_eq!(
        logged_perms(&store),
        [
            perm(Some("Delete temp"), "cancelled", None),
            perm(None, "cancelled", None),
        ]
    );
    assert!(pick!(&seen, AgentEvent::PluginsChanged { .. } => ()).is_empty());
    let titles = pick!(
        &seen,
        AgentEvent::ToolCallRequested { display, .. } => display.title.as_deref()
    );
    assert_eq!(titles, [Some("Delete temp"), None]);
    let failed = ToolOutcome::Completed {
        is_error: true,
        exit: None,
    };
    let outcomes = pick!(&seen, AgentEvent::ToolCallFinished { outcome, .. } => outcome);
    assert_eq!(outcomes, [&failed, &failed]);

    let env = Env::new("ext-perm-wisp");
    fs::write(env.work().join("AGENTS.md"), "Answer briefly.\n").unwrap();
    fs::write(env.work().join("acp-scenario"), "perm-wisp-files").unwrap();
    let config_dir = env.root.join("config");
    let data_dir = env.root.join("data");
    let outside_dir = env.root.join("outside");
    for dir in [&config_dir, &data_dir, &outside_dir] {
        fs::create_dir_all(dir).unwrap();
    }
    let cfg_file = config_dir.join("credentials.json");
    let data_file = data_dir.join("sessions/chat.jsonl");
    let outside_file = outside_dir.join("notes.txt");
    let lines = [
        ("all", &cfg_file),
        ("all", &data_file),
        ("always", &cfg_file),
        ("allow", &data_file),
        ("all", &outside_file),
    ]
    .map(|(offer, path)| format!("{offer}\t{}", path.display()))
    .join("\n");
    fs::write(env.work().join("acp-wisp-paths"), format!("{lines}\n")).unwrap();
    let fake = Fake::with(
        Knobs {
            external: Some(external_launch(&env.work())),
            ..Knobs::default()
        },
        Vec::new(),
    );
    let store = MemoryStore::default();
    let mut kit = kit_with(fake, &env, &store);
    kit.plugin_data = Some(data_dir.join("plugin-data"));
    let built = kit.build(spec(kit::Start::Fresh)).await.unwrap();
    let session = Session::start(built.agent);
    session.send(ClientCommand::send("u1", "run")).await;
    let (_, seen) = finish_turn(session).await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    assert!(pick!(&seen, AgentEvent::PluginsChanged { .. } => ()).is_empty());
    assert_perm(&env, "wisp-1", Some("reject-once"));
    assert_perm(&env, "wisp-2", Some("reject-once"));
    assert_perm(&env, "wisp-3", Some("reject-always"));
    assert_perm(&env, "wisp-4", None);
    assert_perm(&env, "wisp-5", Some("allow-once"));
    assert_eq!(
        logged_perms(&store),
        [
            perm(None, "reject_once", Some("Reject")),
            perm(None, "reject_once", Some("Reject")),
            perm(None, "reject_always", Some("Always reject")),
            perm(None, "cancelled", None),
            perm(None, "allow_once", Some("Allow once")),
        ]
    );
}

#[tokio::test]
async fn external_permission_refusals_and_unsafe_asks_cancel_once_without_canaries() {
    let allow = |t| perm(t, "allow_once", Some("Allow once"));

    let (env, store, _, session) = start_external("ext-perm-noscreen", "perm-ask", None).await;
    session.send(ClientCommand::WindowGone).await;
    session.send(ClientCommand::send("u1", "run")).await;
    let (_, seen) = finish_turn(session).await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    assert_perm(&env, "perm-1", Some("allow-once"));
    assert_eq!(logged_perms(&store), [allow(Some("Run cargo test"))]);

    let (env, store, _, seen) = run_one("ext-perm-busy", "perm-busy", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    for id in ["busy-1", "busy-2"] {
        assert_perm(&env, id, Some("allow-once"));
    }
    assert_eq!(
        logged_perms(&store),
        [allow(Some("First command")), allow(Some("Second command"))]
    );

    let (env, store, _, seen) = run_one("ext-perm-unsafe", "perm-unsafe", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    assert_no_canaries(&store, &seen);
    for id in [
        "unsafe-title",
        "unsafe-parent-home",
        "unsafe-all-opts",
        "mixed-opts",
    ] {
        assert_perm(&env, id, Some("allow-once"));
    }
    assert_eq!(
        logged_perms(&store),
        [
            allow(None),
            allow(None),
            perm(Some("Safe title"), "allow_once", None),
            allow(Some("Mixed options")),
        ]
    );

    let (env, store, _, seen) = run_one("ext-perm-dup", "perm-dup", "run").await;
    assert_completed(&seen, true);
    assert_no_card(&seen);
    let dup1 = perm_reply(&env, "dup-1");
    let first = if dup1 == json!({"outcome": "cancelled"}) {
        perm(Some("First dup"), "cancelled", None)
    } else {
        assert_eq!(
            dup1,
            json!({"outcome": "selected", "optionId": "allow-once"})
        );
        allow(Some("First dup"))
    };
    assert_perm(&env, "dup-2", Some("allow-once"));
    assert_eq!(logged_perms(&store), [first, allow(Some("Second ask"))]);

    let (env, store, _, mut session) = start_external("ext-perm-late", "perm-late", None).await;
    let mut seen = session.turn("u1", "first").await;
    assert!(until(|| log_contains(&env, "\"late-1\"")).await);
    seen.extend(session.finish().await.1);
    assert_no_card(&seen);
    assert_perm(&env, "late-1", None);
    assert!(logged_perms(&store).is_empty());

    let (env, store, _, mut session) =
        start_external("ext-perm-cancelling", "perm-cancelling", None).await;
    session.send(ClientCommand::send("u1", "stop")).await;
    let mut seen = session.until(is_text_delta).await;
    session.send(ClientCommand::Cancel).await;
    seen.extend(finish_turn(session).await.1);
    assert_cancelled(&seen);
    assert_no_card(&seen);
    assert_perm(&env, "stop-1", None);
    assert!(logged_perms(&store).is_empty());
}

#[tokio::test]
async fn external_esc_cancels_gently_and_stops_before_prompt_is_sent() {
    let (env, store, fake, mut session) =
        start_external("ext-esc-grace", "cancel-grace", None).await;
    session.send(ClientCommand::send("u1", "first")).await;
    let mut first = session.until(is_text_delta).await;
    session.send(ClientCommand::Cancel).await;
    first.extend(session.until(is_turn_end).await);
    assert_cancelled(&first);
    assert_eq!(
        pick!(&first, AgentEvent::TextDelta { text, .. } => text.as_str()).concat(),
        "partial more"
    );
    let second = session.turn("u2", "next").await;
    assert_eq!(last_prompt(&env), json!([prompt_text("next")]));
    let (agent, _) = session.finish().await;
    let (_, _, _, rebuilt) = reopen_with(&store, fake);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
    assert_completed(&second, true);
    assert_eq!(method_frames(&env, "initialize").len(), 1);
    assert_eq!(method_frames(&env, "session/cancel").len(), 1);
    assert_eq!(agent.history().len(), 2);
    assert_eq!(typed(&agent, 0), [text("first"), text("next")]);
    assert_eq!(typed(&agent, 1), [text("after cancel")]);

    let (env, _, _, mut session) = start_external("ext-esc-race", "cancel-race-end", None).await;
    session.send(ClientCommand::send("u1", "race")).await;
    session.until(is_text_delta).await;
    session.send(ClientCommand::Cancel).await;
    let (agent, first) = finish_turn(session).await;
    assert_cancelled(&first);
    assert_eq!(method_frames(&env, "session/cancel").len(), 1);
    assert_eq!(agent.history().len(), 1);
    assert_eq!(typed(&agent, 0), [text("race")]);

    let (env, store, _, mut session) = start_external_spec(
        "ext-esc-before",
        "hello",
        |env, _| {
            let work = env.work();
            fs::write(work.join("AGENTS.md"), "@NOTES.md\n").unwrap();
            fs::write(work.join("NOTES.md"), "Keep it brief.\n").unwrap();
        },
        |_| {},
    )
    .await;
    let gate = arm_gate(&BEFORE_PROMPT_GATE, 0);
    session.send(ClientCommand::send("u1", "before")).await;
    gate.wait().await;
    session.send(ClientCommand::Cancel).await;
    gate.wait().await;
    let first = session.until(is_turn_end).await;
    assert_cancelled(&first);
    assert!(method_frames(&env, "session/prompt").is_empty());
    assert_nothing_committed(&store);
    let (_, resumed) = resume_external_agent(&env, &store, "hello").await;
    assert!(resumed.acp_needs_instructions);
    let second = session.turn("u2", "after").await;
    let (agent, _) = session.finish().await;
    assert_completed(&second, true);
    assert_eq!(method_frames(&env, "initialize").len(), 2);
    assert_eq!(method_frames(&env, "session/load").len(), 1);
    assert_eq!(method_frames(&env, "session/prompt").len(), 1);
    let sent = last_prompt(&env);
    assert_eq!(sent.as_array().unwrap().len(), 2, "{sent}");
    let body = sent[0]["text"].as_str().unwrap();
    assert!(body.contains("Keep it brief."), "{body}");
    assert_eq!(sent[1], prompt_text("after"));
    assert_eq!(typed(&agent, 0), [text("after")]);
}

#[tokio::test]
async fn external_reopen_uses_resume_load_and_fresh_fallback_safely() {
    let (env, store, _, mut session) = start_external("ext-reopen", "hello", None).await;
    let session_ids = || {
        let log = log_events(&store);
        pick!(log, LogEvent::AcpSession { session_id } => session_id)
    };
    session.turn("u1", "one").await;
    session.finish().await;

    let (_, agent) = resume_external_agent(&env, &store, "resume").await;
    let AgentEvent::ContextChanged {
        compact_at,
        meter_limit,
        auto_compact,
        ..
    } = agent.context_figures()
    else {
        unreachable!()
    };
    let figures = (compact_at, meter_limit, auto_compact);
    assert_eq!(figures, (None, None, false));
    let mut session = Session::start(agent);
    let mut seen = session.turn("u2", "two").await;
    seen.extend(session.finish().await.1);
    let resumes = method_frames(&env, "session/resume");
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0]["params"]["sessionId"], "sess_abc123def456");
    assert_eq!(last_prompt(&env), json!([prompt_text("two")]));
    assert!(pick!(&seen, AgentEvent::HistoryAdapted { .. } => ()).is_empty());
    let logged = log_events(&store);
    assert_eq!(session_ids(), ["sess_abc123def456"]);
    assert!(!pick!(&logged, LogEvent::AcpUnknown(r) => r.replay).contains(&true));

    let (fake, mut session) = resume_external(&env, &store, "load").await;
    let mut seen = session.turn("u3", "three").await;
    let (agent, rest) = session.finish().await;
    seen.extend(rest);
    let copy = MemoryStore::default();
    let mut writer = copy.clone();
    let all = records(&store);
    let cut = all
        .iter()
        .rposition(
            |r| matches!(&r.event, LogEvent::InputCommitted { inputs, .. } if inputs.is_empty()),
        )
        .unwrap();
    for record in &all[..=cut] {
        writer.append("s1", record).unwrap();
    }
    let (_, _, logged, rebuilt) = reopen_with(&copy, fake);
    assert!(logged.unwrap().last_turn.unwrap().opening_committed);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
    assert_no_canaries(&store, &seen);
    let loads = method_frames(&env, "session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], "sess_abc123def456");
    assert!(pick!(&seen, AgentEvent::HistoryAdapted { .. } => ()).is_empty());
    assert_eq!(last_prompt(&env), json!([prompt_text("three")]));
    let wire = serde_json::to_string(&seen).unwrap();
    let hist = serde_json::to_string(&*agent.history()).unwrap();
    assert!(!wire.contains("capital of France"));
    assert!(!hist.contains("capital of France"));
    let logged = log_events(&store);
    assert_eq!(session_ids(), ["sess_abc123def456"]);
    let replayed = pick!(
        &logged,
        LogEvent::AcpUnknown(UnknownRecord {
            kind: UnknownKind::UnknownUpdate,
            replay: true,
            ..
        }) => ()
    );
    assert_eq!(replayed.len(), 2);

    let mut want_ids = vec!["sess_abc123def456"];
    let start = [
        said("user", "one"),
        said("assistant", AGY_REPLY),
        said("user", "two"),
        said("assistant", AGY_REPLY),
    ];
    let mut u4 = start.to_vec();
    u4.push(said("user", "three"));
    let mut u5 = start.to_vec();
    u5.push(said("user", "three\nfresh"));
    u5.push(said("assistant", AGY_REPLY));
    for (scenario, fresh_id, id, kept) in [
        ("load-missing", "sess_fresh_1", "u4", &u4),
        ("neither", "sess_held_later_0123456789abcdef", "u5", &u5),
    ] {
        fs::write(env.work().join("acp-session-id"), fresh_id).unwrap();
        let (_, mut session) = resume_external(&env, &store, scenario).await;
        let mut seen = session.turn(id, "fresh").await;
        seen.extend(session.finish().await.1);
        assert_no_canaries(&store, &seen);
        let adapted = pick!(&seen, AgentEvent::HistoryAdapted { .. } => ());
        assert!(adapted.is_empty(), "{scenario}");
        let want = json!([carried(kept), prompt_text("fresh")]);
        assert_eq!(last_prompt(&env), want, "{scenario}");
        want_ids.push(fresh_id);
        assert_eq!(session_ids(), want_ids, "{scenario}");
    }

    crate::session::register_secrets(["sess_held_later_0123456789abcdef".to_owned()]);
    fs::write(env.work().join("acp-session-id"), "sess_fresh_3").unwrap();
    let loads_before = method_frames(&env, "session/load").len();
    let (_, mut session) = resume_external(&env, &store, "load").await;
    let mut seen = session.turn("u5b", "after-held").await;
    seen.extend(session.finish().await.1);
    let mut held = u5;
    held.push(said("user", "fresh"));
    held.push(said("assistant", AGY_REPLY));
    assert!(pick!(&seen, AgentEvent::HistoryAdapted { .. } => ()).is_empty());
    let want = json!([carried(&held), prompt_text("after-held")]);
    assert_eq!(last_prompt(&env), want);
    assert!(
        !serde_json::to_string(&seen)
            .unwrap()
            .contains("sess_held_later_0123456789abcdef")
    );
    want_ids.push("sess_fresh_3");
    assert_eq!(method_frames(&env, "session/load").len(), loads_before);
    assert_eq!(session_ids(), want_ids);

    let committed = || {
        let log = log_events(&store);
        (
            pick!(&log, LogEvent::InputCommitted { .. } => ()).len(),
            pick!(&log, LogEvent::MessageCommitted { .. } => ()).len(),
        )
    };
    let before = committed();
    let (fake, session) = resume_external(&env, &store, "text-then-exit").await;
    session.send(ClientCommand::send("u6", "will fail")).await;
    let (agent, seen) = finish_turn(session).await;
    assert_error(&seen, ErrorKind::Other, EXIT_7);
    assert_no_canaries(&store, &seen);
    assert_eq!(committed(), before);
    assert_eq!(last_prompt(&env), json!([prompt_text("will fail")]));
    let (_, _, _, rebuilt) = reopen_with(&store, fake);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
}

async fn rewind_points(session: &mut Session, request: u64) -> Vec<wisp_protocol::PointInfo> {
    let cmd = ClientCommand::RewindPoints {
        request: RequestId(request),
    };
    session.send(cmd).await;
    let seen = session
        .until(|e| matches!(e, AgentEvent::RewindPoints { .. }))
        .await;
    match seen.last() {
        Some(AgentEvent::RewindPoints { points, .. }) => points.clone(),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn external_rewind_opens_a_fresh_session_with_the_kept_turns_as_text() {
    let held = "CANARY-carry-held-0123456789abcdef";
    let (env, store, _, mut session) = start_external("ext-rewind", "hello", None).await;
    let raw = format!("first {held}");
    session.turn("u1", &raw).await;
    session.turn("u2", "second").await;
    session.turn("u3", "third").await;
    crate::session::register_secrets([held.to_owned()]);
    let first = crate::session::read_held().mask(&raw);
    assert!(!first.contains(held));

    let points = rewind_points(&mut session, 1).await;
    assert_eq!(points.len(), 3);
    for p in &points {
        assert!(p.quote.no_cache_quote, "{p:?}");
        assert!(
            p.quote.read_micros.is_none() && p.quote.rewrite_micros.is_none(),
            "{p:?}"
        );
    }
    assert_eq!([&points[1].label, &points[2].label], ["second", "third"]);

    session.rewind(3, 2).await;
    let meter = session
        .until(|e| matches!(e, AgentEvent::ContextChanged { .. }))
        .await;
    assert_eq!(
        pick!(&meter, AgentEvent::ContextChanged { used_estimated, .. } => *used_estimated),
        [true]
    );
    let limits = pick!(
        &meter,
        AgentEvent::ContextChanged {
            compact_at,
            meter_limit,
            auto_compact,
            ..
        } => (*compact_at, *meter_limit, *auto_compact)
    );
    assert_eq!(limits, [(None, None, false)]);
    let after_rewind = "sess_after_rewind";
    fs::write(env.work().join("acp-session-id"), after_rewind).unwrap();
    session.turn("u4", "fourth").await;
    session.turn("u5", "fifth").await;
    session.rewind(5, 3).await;
    session.finish().await;

    let earlier = [
        said("user", &first),
        said("assistant", AGY_REPLY),
        said("user", "second"),
        said("assistant", AGY_REPLY),
    ];
    let prompts = method_frames(&env, "session/prompt");
    let fourth = json!([carried(&earlier), prompt_text("fourth")]);
    assert_eq!(prompts[3]["params"]["prompt"], fourth);
    let fifth = json!([prompt_text("fifth")]);
    assert_eq!(prompts[4]["params"]["prompt"], fifth);
    assert_eq!(method_frames(&env, "session/new").len(), 2);
    assert!(!prompts[3].to_string().contains(held));

    let after_quit = "sess_after_quit";
    fs::write(env.work().join("acp-session-id"), after_quit).unwrap();
    let (_, mut session) = resume_external(&env, &store, "resume").await;
    session.turn("u6", "sixth").await;
    session.finish().await;

    assert!(method_frames(&env, "session/resume").is_empty());
    let mut kept = earlier.to_vec();
    kept.push(said("user", "fourth"));
    kept.push(said("assistant", AGY_REPLY));
    let prompts = method_frames(&env, "session/prompt");
    let sixth = json!([carried(&kept), prompt_text("sixth")]);
    assert_eq!(prompts[5]["params"]["prompt"], sixth);
    let logged = log_events(&store);
    let ids = pick!(&logged, LogEvent::AcpSession { session_id } => session_id.as_str());
    assert_eq!(ids, ["sess_abc123def456", after_rewind, after_quit]);

    let (_, mut session) = resume_external(&env, &store, "text-then-exit").await;
    session.rewind(6, 4).await;
    let uncommitted = "sess_uncommitted";
    fs::write(env.work().join("acp-session-id"), uncommitted).unwrap();
    session.send(ClientCommand::send("u7", "fails")).await;
    let (_, failed) = finish_turn(session).await;
    assert_error(&failed, ErrorKind::Other, EXIT_7);

    let (_, mut session) = resume_external(&env, &store, "resume").await;
    session.turn("u8", "seventh").await;
    session.finish().await;

    let resumes = method_frames(&env, "session/resume");
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0]["params"]["sessionId"], uncommitted);
    let seventh = json!([carried(&kept), prompt_text("seventh")]);
    assert_eq!(last_prompt(&env), seventh);
}

#[tokio::test]
async fn external_rewind_across_thinking_only_turn_and_resume() {
    let (env, store, fake, mut session) = start_external("ext-rewind-thought", "load", None).await;
    session.turn("u1", "one").await;
    session.turn("u2", "two").await;
    session.rewind(2, 1).await;
    session.turn("u3", "three").await;
    let want = json!([carried(&[said("user", "one")]), prompt_text("three")]);
    assert_eq!(last_prompt(&env), want);
    let (agent, _) = session.finish().await;
    let (_, _, _, rebuilt) = reopen_with(&store, fake);
    assert_eq!(rebuilt.unwrap().messages, *agent.history());
    assert_eq!(agent.history().len(), 1);
    assert_eq!(agent.history()[0].role, Role::User);
    assert_eq!(typed(&agent, 0), [text("one"), text("three")]);
}

#[tokio::test]
async fn external_model_offer_and_images_sent_to_agy() {
    let (env, _, _, mut session) = start_external("ext-model", "hello", None).await;
    session.turn("u1", "one").await;
    assert!(method_frames(&env, "session/set_config_option").is_empty());
    set_setting(&mut session, 1, names::MODEL, "model-2").await;
    session.turn("u2", "two").await;
    assert!(method_frames(&env, "session/set_config_option").is_empty());
    set_setting(&mut session, 2, names::MODEL, "model-1").await;
    session.turn("u3", "three").await;
    session.finish().await;

    let frames = acp_received(&env.work());
    let set_at = frames
        .iter()
        .position(|f| f["method"] == "session/set_config_option")
        .unwrap();
    let set_frames = method_frames(&env, "session/set_config_option");
    assert_eq!(set_frames.len(), 1);
    assert_eq!(set_frames[0]["params"]["configId"], "model");
    assert_eq!(set_frames[0]["params"]["value"], "model-1");
    let third_prompt = frames
        .iter()
        .rposition(|f| f["method"] == "session/prompt")
        .unwrap();
    assert!(set_at < third_prompt);

    let (env, store, _, mut session) =
        start_external("ext-model-refused", "set-option-refused", None).await;
    set_setting(&mut session, 1, names::MODEL, "model-2").await;
    session.send(ClientCommand::send("u1", "refuse")).await;
    let first = session.until(is_turn_end).await;
    let refused = "Antigravity refused that model (code -32602).";
    assert_error(&first, ErrorKind::Server, refused);
    assert_nothing_committed(&store);
    assert_no_canaries(&store, &first);
    set_setting(&mut session, 2, names::MODEL, "model-1").await;
    let second = session.turn("u2", "keep alive").await;
    session.finish().await;
    assert_completed(&second, true);
    assert_eq!(method_frames(&env, "initialize").len(), 1);

    let (env, _, _, mut session) =
        start_external("ext-model-order", "set-option-then-update", None).await;
    set_setting(&mut session, 1, names::MODEL, "model-2").await;
    session.turn("u1", "one").await;
    session.turn("u2", "two").await;
    session.finish().await;
    assert_eq!(method_frames(&env, "session/set_config_option").len(), 2);

    let (env, store, _, session) = start_external("ext-no-images", "no-images", None).await;
    let cmd = with_images("u1", "describe this", vec![image()]);
    session.send(cmd).await;
    let (agent, seen) = finish_turn(session).await;
    assert_completed(&seen, true);
    let note = "[image #1 couldn't be processed: this model can't take it]";
    assert_eq!(
        method_frames(&env, "session/prompt")[0]["params"]["prompt"],
        json!([
            {"type": "text", "text": note},
            {"type": "text", "text": "describe this"},
        ])
    );
    let withdrawn = pick!(&seen, AgentEvent::AttachmentsWithdrawn { step, .. } => *step);
    assert_eq!(withdrawn, [1]);
    let logged = log_events(&store);
    let logged_w = pick!(
        &logged,
        LogEvent::AttachmentsWithdrawn { turn, step, .. } => (*turn, *step)
    );
    assert_eq!(logged_w, [(1, 1)]);
    let want = [text(note), text("describe this")];
    assert_eq!(typed(&agent, 0), want);
}

#[tokio::test]
async fn external_effort_is_sent_to_agy_and_max_fits_to_xhigh() {
    let medium = kit::Choices {
        effort: Effort::Medium,
        ..choices()
    };
    let (env, _, _, mut session) =
        start_external_choices("ext-effort-med", "hello", medium, |_| {}).await;
    session.turn("u1", "one").await;
    set_setting(&mut session, 1, names::EFFORT, "low").await;
    session.turn("u2", "two").await;
    session.finish().await;

    let frames = acp_received(&env.work());
    let prompts: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, f)| (f["method"] == "session/prompt").then_some(i))
        .collect();
    assert_eq!(prompts.len(), 2);
    let levels: Vec<(usize, &str)> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let is_level = f["method"] == "session/set_config_option"
                && f["params"]["configId"] == "thought_level";
            is_level.then(|| (i, f["params"]["value"].as_str().unwrap()))
        })
        .collect();
    assert_eq!(levels.len(), 2);
    assert_eq!(levels[0].1, "medium");
    assert!(levels[0].0 < prompts[0]);
    assert_eq!(levels[1].1, "low");
    assert!(prompts[0] < levels[1].0 && levels[1].0 < prompts[1]);

    let max = kit::Choices {
        effort: Effort::Max,
        ..choices()
    };
    let (env, store, _, mut session) =
        start_external_choices("ext-effort-max", "hello", max, |_| {}).await;
    let mut seen = session.turn("u1", "go").await;
    seen.extend(session.finish().await.1);

    let set_frames = method_frames(&env, "session/set_config_option");
    assert_eq!(set_frames.len(), 1);
    assert_eq!(set_frames[0]["params"]["configId"], "thought_level");
    assert_eq!(set_frames[0]["params"]["value"], "xhigh");
    let changed = pick!(
        &seen,
        AgentEvent::SettingsChanged {
            answers,
            model,
            effort,
            cache,
            turn,
            ..
        } => (*answers, model.as_str(), *effort, cache, *turn)
    );
    assert_eq!(
        changed,
        [(None, "model-1", Effort::Xhigh, &CacheEffect::Kept, Some(1))]
    );
    let logged = log_events(&store);
    let log_changes = pick!(
        &logged,
        LogEvent::SettingsChanged {
            model,
            effort,
            cache,
            turn,
            ..
        } => (model.as_str(), *effort, cache, *turn)
    );
    assert_eq!(
        log_changes,
        [("model-1", Effort::Xhigh, &CacheEffect::Kept, Some(1))]
    );

    let refused = kit::Choices {
        effort: Effort::Medium,
        ..choices()
    };
    let (env, store, _, mut session) =
        start_external_choices("ext-lvl-refused", "set-option-refused", refused, |_| {}).await;
    session.send(ClientCommand::send("u1", "refuse")).await;
    let first = session.until(is_turn_end).await;
    assert_error(
        &first,
        ErrorKind::Server,
        "Antigravity reported an error (code -32602).",
    );
    assert_nothing_committed(&store);
    set_setting(&mut session, 1, names::EFFORT, "high").await;
    let second = session.turn("u2", "keep alive").await;
    session.finish().await;
    assert_completed(&second, true);
    assert_eq!(method_frames(&env, "initialize").len(), 1);
}

#[tokio::test]
async fn external_failed_turn_resumes_on_agys_pair_without_pending_change() {
    let max = kit::Choices {
        effort: Effort::Max,
        ..choices()
    };
    let (env, store, _, mut session) =
        start_external_choices("ext-lvl-resume", "set-option-refused", max, |_| {}).await;
    session.send(ClientCommand::send("u1", "refuse")).await;
    let first = session.until(is_turn_end).await;
    assert_error(
        &first,
        ErrorKind::Server,
        "Antigravity reported an error (code -32602).",
    );
    session.finish().await;

    let (_, resumed) = resume_external_agent(&env, &store, "hello").await;
    let notice = resumed.resume_notice_text().unwrap();
    assert!(notice.starts_with("Resumed session "), "{notice}");
    assert!(
        !notice.contains("cache") && !notice.contains("rewrites"),
        "{notice}"
    );
    assert_eq!(resumed.cache_rebuild(), None);
    assert_eq!(resumed.resume_quote(), None);
    let now = resumed.now();
    assert_eq!(now.model, "model-1");
    assert_eq!(now.effort, Effort::Xhigh);
    assert_eq!(now.next, None);

    let mut session = Session::start(resumed);
    session
        .send(ClientCommand::Retry {
            turn: 1,
            endpoint: None,
            request: RequestId(1),
        })
        .await;
    let second = session.until(is_turn_end).await;
    session.finish().await;
    assert_completed(&second, true);
    let logged = log_events(&store);
    let retried = pick!(
        &logged,
        LogEvent::TurnStarted {
            retry_of: Some(1),
            model,
            effort,
            ..
        } => (model.as_deref(), *effort)
    );
    assert_eq!(retried, [(Some("model-1"), Some(Effort::Xhigh))]);

    let with_loss = sections::copied(&store, |record| {
        if let LogEvent::TurnStarted {
            retry_of: Some(1),
            images,
            ..
        } = &mut record.event
        {
            images.push(wisp_protocol::log::ImageRef {
                sha256: "missing".into(),
                media_type: ImageType::Png,
                bytes: 64,
                width: 1,
                height: 1,
            });
        }
    });
    let flags = vec![flag(names::MODEL, "model-2"), flag(names::EFFORT, "low")];
    let (_, flagged) = resume_external_with(&env, &with_loss, "hello", flags).await;
    let notice = flagged.resume_notice_text().unwrap();
    assert!(
        notice.contains("An image this session sent is no longer available."),
        "{notice}"
    );
    assert!(
        notice.contains("From your next message: model model-2, effort low."),
        "{notice}"
    );
    assert!(
        !notice.contains("cache") && !notice.contains("rewrites") && !notice.contains("reasoning"),
        "{notice}"
    );
}

#[tokio::test]
async fn external_empty_or_unoffered_model_takes_agys_current_and_replays_turn() {
    for (case, start_model) in [
        ("ext-fill-empty", String::new()),
        ("ext-fill-unoffered", MODEL.to_owned()),
    ] {
        let pick = kit::Choices {
            model: start_model,
            ..choices()
        };
        let (env, store, _, mut session) =
            start_external_choices(case, "hello", pick, |_| {}).await;
        let mut seen = session.turn("u1", "hi").await;
        seen.extend(session.finish().await.1);

        assert!(
            method_frames(&env, "session/set_config_option").is_empty(),
            "{case}"
        );
        let changed = pick!(
            &seen,
            AgentEvent::SettingsChanged {
                answers,
                model,
                effort,
                cache,
                turn,
                ..
            } => (*answers, model.as_str(), *effort, cache, *turn)
        );
        assert_eq!(
            changed,
            [(None, "model-1", Effort::High, &CacheEffect::Kept, Some(1))],
            "{case}"
        );
        let logged = log_events(&store);
        let log_changes = pick!(
            &logged,
            LogEvent::SettingsChanged {
                model,
                effort,
                cache,
                turn,
                ..
            } => (model.as_str(), *effort, cache, *turn)
        );
        assert_eq!(
            log_changes,
            [("model-1", Effort::High, &CacheEffect::Kept, Some(1))],
            "{case}"
        );
        let replayed = crate::resume::transcript(
            &crate::test_guard::records(&store),
            &crate::tool::Toolbox::default(),
            None,
        );
        let replayed_changes = pick!(
            &replayed,
            AgentEvent::SettingsChanged {
                answers,
                model,
                effort,
                cache,
                turn,
                ..
            } => (*answers, model.as_str(), *effort, cache, *turn)
        );
        assert_eq!(
            replayed_changes,
            [(None, "model-1", Effort::High, &CacheEffect::Kept, Some(1))],
            "{case}"
        );
    }
}

#[tokio::test]
async fn external_pending_pick_during_startup_suppresses_first_turn_fill_and_runs_next_turn() {
    let (env, store, _, mut session) = start_external("ext-gate-pick", "gate-init", None).await;
    session.send(ClientCommand::send("u1", "first")).await;
    pid_in(&env.work().join("acp-agent.pid")).await;
    set_setting(&mut session, 1, names::EFFORT, "low").await;
    fs::write(env.work().join("acp-release"), "1").unwrap();
    let first = session.until(is_turn_end).await;
    assert_completed(&first, true);
    assert!(pick!(&first, AgentEvent::SettingsChanged { .. } => ()).is_empty());
    let after_first = log_events(&store);
    let logged_first = pick!(
        &after_first,
        LogEvent::SettingsChanged {
            model,
            effort,
            turn,
            ..
        } => (model.as_str(), *effort, *turn)
    );
    assert_eq!(logged_first.last(), Some(&(MODEL, Effort::Low, None)));

    let second = session.turn("u2", "second").await;
    session.finish().await;
    assert_completed(&second, true);
    let changed = pick!(
        &second,
        AgentEvent::SettingsChanged {
            answers,
            model,
            effort,
            cache,
            turn,
            ..
        } => (*answers, model.as_str(), *effort, cache, *turn)
    );
    assert_eq!(
        changed,
        [(None, "model-2", Effort::Low, &CacheEffect::Kept, Some(2))]
    );
    let frames = acp_received(&env.work());
    let set_at = frames
        .iter()
        .position(|f| f["method"] == "session/set_config_option")
        .unwrap();
    let second_prompt = frames
        .iter()
        .rposition(|f| f["method"] == "session/prompt")
        .unwrap();
    assert!(set_at < second_prompt);
    let set_frames = method_frames(&env, "session/set_config_option");
    assert_eq!(set_frames.len(), 1);
    assert_eq!(set_frames[0]["params"]["configId"], "thought_level");
    assert_eq!(set_frames[0]["params"]["value"], "low");
}

#[tokio::test]
async fn external_chat_wakes_when_idle_with_open_checklist_like_any_chat() {
    let env = Env::new("ext-idle-wake");
    let launch = external_launch(&env.work());
    for external in [None, Some(launch)] {
        let fake = Fake::with(
            Knobs {
                external,
                ..Knobs::default()
            },
            Vec::new(),
        );
        let store = MemoryStore::default();
        let kit = kit_with(fake, &env, &store);
        let built = kit.build(spec(kit::Start::Fresh)).await.unwrap();
        let (mut agent, _service) = crate::agents::attach_test_tree_stuck(built.agent, 10);
        agent.todos.push(TodoItem {
            text: "Finish".into(),
            status: TodoStatus::Pending,
            section: None,
        });
        assert!(agent.idle_wake_at().is_some());
    }
}

#[tokio::test]
async fn external_chat_starts_agy_in_the_workspace_root() {
    let (env, _, _, mut session) = start_external_with("ext-cwd", "hello", |launch| {
        let dir = launch.cwd.join("other-cwd");
        fs::create_dir_all(&dir).unwrap();
        launch.cwd = dir;
    })
    .await;
    let seen = session.turn("u1", "where").await;
    session.finish().await;
    assert_completed(&seen, true);
    assert!(!method_frames(&env, "session/prompt").is_empty());
}

fn connect_both(kit: &mut Kit, agy: &Arc<Fake>, ordinary: &Arc<Fake>, start_on: &str) {
    let ready = vec![
        Connection {
            name: "antigravity".into(),
            provider: agy.clone(),
            context: log_context(),
            priced: false,
        },
        Connection {
            name: "work".into(),
            provider: ordinary.clone(),
            context: log_context(),
            priced: true,
        },
    ];
    let provider = if start_on == "work" {
        ordinary.clone()
    } else {
        agy.clone()
    };
    let start_on = start_on.to_owned();
    kit.connect = Arc::new(move |path: &str| {
        assert_eq!(path, kit::ROOT);
        Ok(kit::Connected {
            provider: provider.clone(),
            ready: ready.clone(),
            unavailable: Vec::new(),
            active: start_on.clone(),
            env_account: None,
        })
    });
}

async fn resume_beside(
    env: &Env,
    store: &MemoryStore,
    agy: &Arc<Fake>,
    ordinary: &Arc<Fake>,
    start_on: Option<&str>,
) -> Agent {
    let (log, recovered, logged, rebuilt) = reopen_with(store, ordinary.clone());
    let logged = logged.unwrap();
    let start_on = start_on.or(logged.endpoint()).unwrap();
    let mut kit = kit_with(agy.clone(), env, store);
    connect_both(&mut kit, agy, ordinary, start_on);
    let built = kit
        .build(spec_resumed(log, &recovered, &logged, rebuilt))
        .await
        .unwrap();
    built.agent
}

fn to_agy(req: u64) -> ClientCommand {
    let endpoint = Some("antigravity".into());
    ClientCommand::shortcut(RequestId(req), endpoint, None, None)
}

fn to_work(req: u64) -> ClientCommand {
    let endpoint = Some("work".into());
    let model = Some(MODEL.into());
    ClientCommand::shortcut(RequestId(req), endpoint, model, None)
}

fn assert_work(events: &[AgentEvent]) {
    let ends = turn_ends(events);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(completed(ends[0]), "{:?}", ends[0]);
}

async fn agy_beside_ordinary(
    case: &str,
    scenario: &str,
    steps: Vec<crate::agent::testing::Step>,
    start_on: &str,
) -> (Env, MemoryStore, Arc<Fake>, Arc<Fake>, Agent) {
    use crate::endpoints::ProviderKind;

    let env = Env::new(case);
    fs::write(env.work().join("AGENTS.md"), "Answer briefly.\n").unwrap();
    fs::write(env.work().join("acp-scenario"), scenario).unwrap();
    let agy = Fake::with(
        Knobs {
            kind: Some(ProviderKind::Antigravity),
            external: Some(external_launch(&env.work())),
            ..Knobs::default()
        },
        Vec::new(),
    );
    let ordinary = Fake::new(steps);
    let store = MemoryStore::default();
    let mut kit = kit_with(agy.clone(), &env, &store);
    connect_both(&mut kit, &agy, &ordinary, start_on);
    let built = kit.build(spec(kit::Start::Fresh)).await.unwrap();
    (env, store, agy, ordinary, built.agent)
}

async fn open_saving(
    case: &str,
    scenario: &str,
    offer: &Arc<crate::models::list::ModelList>,
) -> (Env, tempfile::TempDir, Session) {
    let (env, _, agy, ordinary, agent) =
        agy_beside_ordinary(case, scenario, Vec::new(), "antigravity").await;
    agy.knobs(|k| {
        k.list = Some(offer.clone());
        k.fresh = Some(offer.clone());
    });
    let dir = tempfile::tempdir().unwrap();
    let catalog = crate::endpoints::catalog::LiveCatalog::new(kit::Connected {
        provider: agy.clone(),
        ready: vec![
            Connection {
                name: "antigravity".into(),
                provider: agy,
                context: log_context(),
                priced: false,
            },
            Connection {
                name: "work".into(),
                provider: ordinary,
                context: log_context(),
                priced: true,
            },
        ],
        unavailable: Vec::new(),
        active: "antigravity".into(),
        env_account: None,
    })
    .with_lists(Some(dir.path().to_path_buf()));
    let session = Session::start(agent.with_endpoint_catalog(Some(catalog)));
    (env, dir, session)
}

fn config_set(frame: &Value) -> (&str, &str) {
    let id = frame["params"]["configId"].as_str().unwrap();
    (id, frame["params"]["value"].as_str().unwrap())
}

#[tokio::test]
async fn external_offer_is_saved_and_a_listed_gemini_pick_reaches_agy() {
    use crate::models::list::{ModelList, SavedList};

    let levels = [Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh];
    let ids = ["gemini-4-carbon", "gemini-4-neon"];
    let list = ModelList::from_offer(ids.map(str::to_owned), &levels).unwrap();
    let offer = Arc::new(list);

    let (env, dir, mut session) = open_saving("ext-offer-saved", "gemini-offer", &offer).await;
    session.turn("u1", "one").await;
    set_setting(&mut session, 1, names::MODEL, "gemini-4-neon").await;
    set_setting(&mut session, 2, names::EFFORT, "low").await;
    session.turn("u2", "two").await;
    session.finish().await;

    let frames = acp_received(&env.work());
    let prompts: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, f)| (f["method"] == "session/prompt").then_some(i))
        .collect();
    assert_eq!(prompts.len(), 2);
    let sets: Vec<(usize, &str, &str)> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f["method"] == "session/set_config_option")
        .map(|(i, f)| {
            let (id, value) = config_set(f);
            (i, id, value)
        })
        .collect();
    assert_eq!(sets.len(), 2);
    assert_eq!((sets[0].1, sets[0].2), ("model", "gemini-4-neon"));
    assert_eq!((sets[1].1, sets[1].2), ("thought_level", "low"));
    assert!(prompts[0] < sets[0].0 && sets[0].0 < prompts[1]);
    assert!(prompts[0] < sets[1].0 && sets[1].0 < prompts[1]);
    let saved = SavedList::load(dir.path(), "fake-list").unwrap();
    assert_eq!(saved.list.ids(), ["gemini-4-carbon", "gemini-4-neon"]);
    assert_eq!(saved.list.find("gemini-4-neon").unwrap().levels(), levels);
    assert_eq!(saved.default_model.as_deref(), Some("gemini-4-neon"));

    let (_env, dir, mut session) =
        open_saving("ext-offer-update", "set-option-then-update", &offer).await;
    set_setting(&mut session, 1, names::MODEL, "model-2").await;
    session.turn("u1", "one").await;
    session.finish().await;
    let saved = SavedList::load(dir.path(), "fake-list").unwrap();
    assert_eq!(saved.list.ids(), ["model-1", "model-2"]);
    assert_eq!(saved.default_model.as_deref(), Some("model-1"));
}

#[tokio::test]
async fn external_switch_fits_the_new_models_levels_and_saves_each_models_own() {
    use crate::models::list::{ModelList, SavedList};

    let levels = [Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh];
    let ids = ["model-1", "model-2"];
    let list = ModelList::from_offer(ids.map(str::to_owned), &levels).unwrap();
    let offer = Arc::new(list);
    let (env, dir, mut session) = open_saving("ext-levels", "levels-by-model", &offer).await;
    set_setting(&mut session, 1, names::MODEL, "model-1").await;
    set_setting(&mut session, 2, names::EFFORT, "xhigh").await;
    session.turn("u1", "one").await;
    set_setting(&mut session, 3, names::MODEL, "model-2").await;
    let mut second = session.turn("u2", "two").await;
    second.extend(session.finish().await.1);

    let frames = method_frames(&env, "session/set_config_option");
    let sets: Vec<(&str, &str)> = frames.iter().map(config_set).collect();
    assert_eq!(sets, [("thought_level", "xhigh"), ("model", "model-2")]);
    let changed = pick!(
        &second,
        AgentEvent::SettingsChanged {
            answers: None,
            model,
            effort,
            turn,
            ..
        } => (model.as_str(), *effort, *turn)
    );
    assert_eq!(changed, [("model-2", Effort::High, Some(2))]);
    let saved = SavedList::load(dir.path(), "fake-list").unwrap();
    assert_eq!(saved.list.ids(), ids);
    assert_eq!(saved.list.find("model-1").unwrap().levels(), levels);
    let fewer = [Effort::Low, Effort::High];
    assert_eq!(saved.list.find("model-2").unwrap().levels(), fewer);
    assert_eq!(saved.default_model.as_deref(), Some("model-2"));
}

#[tokio::test]
async fn a_chat_switches_to_antigravity_and_back_like_any_account() {
    use crate::agent::testing::{B, assert_prefix_kept, done};
    use wisp_protocol::settings::SwitchTarget;

    let steps = vec![
        done(&[B::Think("plan"), B::Text("on work")]),
        done(&[B::Text("work again")]),
    ];
    let (env, _, agy, ordinary, agent) =
        agy_beside_ordinary("ext-round-trip", "hello", steps, "work").await;
    let targets = agent.switch_targets(&agent.next_pair());
    let names = |t: &SwitchTarget, account: &str| match t {
        SwitchTarget::Endpoint(n) | SwitchTarget::Pair { endpoint: n, .. } => n == account,
        _ => false,
    };
    assert!(targets.iter().any(|(t, ..)| names(t, "work")));
    assert!(targets.iter().any(|(t, ..)| names(t, "antigravity")));

    let mut session = Session::start(agent);
    assert_work(&session.turn("u1", "one").await);

    settle(&mut session, 1, to_agy(1)).await;
    let points = rewind_points(&mut session, 10).await;
    assert_eq!(points.len(), 1);
    assert!(points[0].quote.no_cache_quote);
    assert!(points[0].quote.read_micros.is_none() && points[0].quote.rewrite_micros.is_none());
    assert_completed(&session.turn("u2", "two").await, true);
    let first = [said("user", "one"), said("assistant", "on work")];
    let want = json!([carried(&first), prompt_text("two")]);
    assert_eq!(last_prompt(&env), want);
    let pid = pid_in(&env.work().join("acp-agent.pid")).await;

    settle(&mut session, 2, to_work(2)).await;
    let points = rewind_points(&mut session, 11).await;
    assert_eq!(points.len(), 2);
    assert!(points.iter().all(|p| !p.quote.no_cache_quote));
    assert!(points[1].quote.prefix_tokens > 0);
    assert_work(&session.turn("u3", "three").await);
    assert!(gone(pid).await);

    settle(&mut session, 3, to_agy(3)).await;
    assert_completed(&session.turn("u4", "four").await, true);
    let second = [said("user", "three"), said("assistant", "work again")];
    let want = json!([carried(&second), prompt_text("four")]);
    assert_eq!(last_prompt(&env), want);
    let resumes = method_frames(&env, "session/resume").len();
    let loads = method_frames(&env, "session/load").len();
    assert_eq!(resumes + loads, 1);

    session.finish().await;
    let sent = ordinary.sent();
    assert_eq!(sent.len(), 2);
    assert_prefix_kept(&sent);
    assert!(agy.sent().is_empty());
}

#[tokio::test]
async fn a_chat_resumed_away_from_antigravity_carries_the_missed_turns_once() {
    use crate::agent::testing::{B, done};

    let steps = vec![
        done(&[B::Think("plan"), B::Text("on work")]),
        done(&[B::Text("work again")]),
    ];
    let (env, store, agy, ordinary, agent) =
        agy_beside_ordinary("ext-resume-away", "hello", steps, "work").await;

    let mut session = Session::start(agent);
    assert_work(&session.turn("u1", "one").await);
    settle(&mut session, 1, to_agy(1)).await;
    assert_completed(&session.turn("u2", "two").await, true);
    settle(&mut session, 2, to_work(2)).await;
    assert_work(&session.turn("u3", "three").await);
    session.finish().await;

    let resumed = resume_beside(&env, &store, &agy, &ordinary, None).await;
    assert_eq!(resumed.endpoint_name(), "work");
    let mut session = Session::start(resumed);
    settle(&mut session, 3, to_agy(3)).await;
    assert_completed(&session.turn("u4", "four").await, true);
    let resumes = method_frames(&env, "session/resume").len();
    let loads = method_frames(&env, "session/load").len();
    assert_eq!(resumes + loads, 1);
    let missed = [said("user", "three"), said("assistant", "work again")];
    let want = json!([carried(&missed), prompt_text("four")]);
    assert_eq!(last_prompt(&env), want);
    session.finish().await;

    let resumed = resume_beside(&env, &store, &agy, &ordinary, None).await;
    assert_eq!(resumed.endpoint_name(), "antigravity");
    let mut session = Session::start(resumed);
    assert_completed(&session.turn("u5", "five").await, true);
    assert_eq!(last_prompt(&env), json!([prompt_text("five")]));
    session.finish().await;
}

#[tokio::test]
async fn a_chat_started_on_antigravity_sends_work_the_request_a_work_chat_sends() {
    use crate::agent::testing::{B, done};

    let mut requests = Vec::new();
    for active in ["antigravity", "work"] {
        let case = format!("ext-same-{active}");
        let steps = vec![done(&[B::Text("on work")])];
        let (_, _, _, ordinary, agent) = agy_beside_ordinary(&case, "hello", steps, active).await;
        let mut session = Session::start(agent);
        if active == "antigravity" {
            let endpoint = Some("work".into());
            let model = Some(MODEL.into());
            let cmd = ClientCommand::shortcut(RequestId(1), endpoint, model, None);
            settle(&mut session, 1, cmd).await;
        }
        let turn = session.turn("u1", "one").await;
        assert!(completed(turn_ends(&turn)[0]));
        session.finish().await;
        requests.push(ordinary.sent().remove(0));
    }
    assert_eq!(requests[0].session.system, requests[1].session.system);
    assert_eq!(
        requests[0].session.instructions,
        requests[1].session.instructions
    );
    assert_eq!(
        serde_json::to_string(&requests[0].tools).unwrap(),
        serde_json::to_string(&requests[1].tools).unwrap()
    );
}

#[tokio::test]
async fn external_auth_error_offers_retry_and_switch_and_retry_completes() {
    let (env, store, agy, ordinary, agent) =
        agy_beside_ordinary("ext-auth-retry", "auth-once", Vec::new(), "antigravity").await;
    agy.knobs(|k| k.billing = Some(wisp_protocol::Billing::AntigravityPlan));
    let mut session = Session::start(agent);

    session.send(ClientCommand::send("u1", "hello")).await;
    let first = session.until(is_turn_end).await;
    assert_error_offer(&first, ErrorKind::Other, AUTH_REQUIRED, true);
    assert_eq!(
        pick!(&first, AgentEvent::TurnEnded { stats, .. } => stats.billing),
        vec![Some(wisp_protocol::Billing::AntigravityPlan)]
    );
    assert_nothing_committed(&store);
    assert_no_canaries(&store, &first);
    let logged = records(&store);
    let replayed = crate::resume::transcript(&logged, &crate::tool::Toolbox::default(), None);
    assert_eq!(
        pick!(&replayed, AgentEvent::TurnEnded { stats, .. } => stats.billing),
        vec![Some(wisp_protocol::Billing::AntigravityPlan)]
    );
    let mut snapshot = MemoryStore::default();
    for record in &logged {
        snapshot.append("s1", record).unwrap();
    }
    let resumed_offer = resume_beside(&env, &snapshot, &agy, &ordinary, None).await;
    assert!(matches!(
        resumed_offer.retry_offer(),
        Some((
            1,
            RetryOffer {
                retry: true,
                switch: true,
                ..
            }
        ))
    ));

    session
        .send(ClientCommand::Retry {
            turn: 1,
            endpoint: None,
            request: RequestId(1),
        })
        .await;
    let second = session.until(is_turn_end).await;
    let (agent, rest) = session.finish().await;
    assert_completed(&second, true);
    assert_eq!(
        pick!(&second, AgentEvent::TurnEnded { stats, .. } => stats.billing),
        vec![None]
    );
    assert!(turn_ends(&rest).is_empty());
    assert_eq!(
        pick!(&second, AgentEvent::TextDelta { text, .. } => text.as_str()).concat(),
        "retried ok"
    );
    assert_eq!(agent.history().len(), 2);
    assert_eq!(typed(&agent, 0), [text("hello")]);
    assert_eq!(agent.history()[1].content, [text("retried ok")]);
    assert_eq!(method_frames(&env, "session/new").len(), 2);
}

#[tokio::test]
async fn external_auth_error_restores_retry_offer_after_resume_and_completes() {
    let (env, store, _, mut session) =
        start_external("ext-auth-resume-retry", "auth-once", None).await;
    session.send(ClientCommand::send("u1", "hello")).await;
    let first = session.until(is_turn_end).await;
    assert_error(&first, ErrorKind::Other, AUTH_REQUIRED);
    session.finish().await;

    let (_, resumed) = resume_external_agent(&env, &store, "auth-once").await;
    let (turn, offer) = resumed.retry_offer().unwrap();
    assert_eq!(turn, 1);
    assert!(offer.retry && !offer.switch, "{offer:?}");
    let mut session = Session::start(resumed);
    session
        .send(ClientCommand::Retry {
            turn: 1,
            endpoint: None,
            request: RequestId(1),
        })
        .await;
    let second = session.until(is_turn_end).await;
    let (agent, rest) = session.finish().await;
    assert_completed(&second, true);
    assert!(turn_ends(&rest).is_empty());
    assert_eq!(
        pick!(&second, AgentEvent::TextDelta { text, .. } => text.as_str()).concat(),
        "retried ok"
    );
    assert_eq!(agent.history().len(), 2);
    assert_eq!(typed(&agent, 0), [text("hello")]);
    assert_eq!(agent.history()[1].content, [text("retried ok")]);
    assert_eq!(method_frames(&env, "session/new").len(), 2);
}

fn bash(command: &str) -> Value {
    json!({"name": "bash", "arguments": {"command": command}})
}

fn wisp_runs(seen: &[AgentEvent]) -> Vec<(&str, &ToolOutcome)> {
    let commands = pick!(
        seen,
        AgentEvent::ToolCallRequested { input, .. } => input["command"].as_str().unwrap_or_default()
    );
    let outcomes = pick!(seen, AgentEvent::ToolCallFinished { outcome, .. } => outcome);
    assert_eq!(commands.len(), outcomes.len(), "{seen:?}");
    commands.into_iter().zip(outcomes).collect()
}

#[tokio::test]
async fn external_agy_calls_wisp_tools_with_wisps_card_and_without_secrets() {
    const HIDDEN: &str = "CANARY-acp-hidden-mcp-srv-0123";
    let (visible, hide) = ("mcp__local__z_echo", format!("mcp__{HIDDEN}__z_echo"));
    let command = crate::test_guard::secret_probe();
    let (env, store, _, mut kit) = external_kit("ext-wisp-tools", "wisp-tools", |_| {});
    let server = crate::config::McpServer {
        command: crate::test_guard::mcp_server(),
        args: vec!["text".into()],
        keys: Vec::new(),
    };
    let mut servers = std::collections::BTreeMap::new();
    servers.insert("local".to_owned(), server.clone());
    servers.insert(HIDDEN.to_owned(), server);
    kit.mcp = crate::mcp::Service::new(servers, env.work(), None);
    kit.mcp.connect("local").await.unwrap();
    kit.mcp.connect(HIDDEN).await.unwrap();
    let reg = registry(Tools::Default);
    kit.tools = Arc::new(crate::plugin::Tools::new(reg.clone(), reg.default_on()));
    let mut built = kit.build(spec(kit::Start::Fresh)).await.unwrap();
    let mut toolbox = built.agent.toolbox().clone();
    toolbox.turn_on(visible);
    toolbox.turn_on(&hide);
    built.agent.set_toolbox(toolbox);
    let sent_before = built.agent.sent.clone();
    crate::session::register_secrets([HIDDEN.to_owned()]);
    let session = Session::start(built.agent);
    let calls = [
        bash(command),
        json!({"name": "keep_secret", "arguments": {"name": "Y_TOKEN", "command": "printf y"}}),
        json!({"name": visible, "arguments": {}}),
        json!({"name": &hide, "arguments": {}}),
        json!({"name": format!("unlisted-{HIDDEN}"), "arguments": {}}),
    ];
    acp_tool_calls(&env.work(), &calls);
    session.send(ClientCommand::send("u1", "run")).await;
    let (agent, seen) = finish_turn(session).await;

    let offered = &method_frames(&env, "session/new")[0]["params"]["mcpServers"];
    assert_eq!(offered[0]["name"], "wisp");
    assert_eq!(offered[0]["command"], acp_agent());
    assert_eq!(offered[0]["args"][0], TOOLS_ARG);
    let listed = fs::read_to_string(env.work().join("acp-tools-listed")).unwrap();
    assert!(!listed.to_ascii_lowercase().contains("canary"), "{listed}");
    let listed: Vec<Value> = serde_json::from_str(&listed).unwrap();
    let names: Vec<&str> = listed
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"bash"), "{names:?}");
    assert!(names.contains(&visible), "{names:?}");
    for barred in ["web_search", "keep_secret", "ask_secret", hide.as_str()] {
        assert!(!names.contains(&barred), "{names:?}");
    }
    let results: Vec<Value> = fs::read_to_string(env.work().join("acp-tool-results.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(results.len(), 5, "{results:?}");
    let ran = &results[0]["result"];
    assert_eq!(ran["isError"], false, "{ran}");
    let output = ran["content"][0]["text"].as_str().unwrap_or_default();
    assert!(output.contains("<||plain>"), "{ran}");
    let refused = &results[1]["result"];
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(
        refused["content"][0]["text"],
        format!("keep_secret {NOT_LISTED}")
    );
    let mcp_ran = &results[2]["result"];
    assert_eq!(mcp_ran["isError"], false, "{mcp_ran}");
    assert!(mcp_ran.to_string().contains("MCP result"), "{mcp_ran}");
    for missed in [&results[3]["result"], &results[4]["result"]] {
        assert_eq!(missed["isError"], true, "{missed}");
        let text = missed["content"][0]["text"].as_str().unwrap_or_default();
        assert!(!text.to_ascii_lowercase().contains("canary"), "{missed}");
        assert!(text.contains(crate::session::REDACTED), "{missed}");
    }
    let requested = pick!(
        &seen,
        AgentEvent::ToolCallRequested { call_id, tool, refused, .. } => (call_id, tool, *refused)
    );
    assert_eq!(requested.len(), 2, "{requested:?}");
    assert_eq!((requested[0].1.as_str(), requested[0].2), ("bash", false));
    assert_eq!((requested[1].1.as_str(), requested[1].2), (visible, false));
    let finished = pick!(&seen, AgentEvent::ToolCallFinished { call_id, .. } => call_id);
    assert_eq!(finished, [requested[0].0, requested[1].0]);
    assert!(pick!(&seen, AgentEvent::PluginsChanged { .. } => ()).is_empty());
    assert!(
        matches!(
            turn_ends(&seen)[..],
            [TurnOutcome::Completed { tool_calls: 2, .. }]
        ),
        "{seen:?}"
    );
    assert_eq!(agent.sent, sent_before);
    assert_eq!(agent.history().len(), 2);
    assert_eq!(agent.history()[1].content, [text("done")]);
    assert_no_canaries(&store, &seen);
    assert!(agent.caller().secretless);
    assert!(agent.wisp_dirs.iter().any(|dir| is_tools_folder(dir)));
}

#[tokio::test]
async fn external_unreached_tools_show_the_line_once_and_the_chat_goes_on() {
    let line = PluginNote {
        plugin: PROVIDER_ANTIGRAVITY.to_owned(),
        message: NOT_REACHED.to_owned(),
    };
    for relay in [Some("no-relay"), None] {
        let (_env, _, _, mut session) =
            start_external_with("ext-tools-unreached", "wisp-tools", |launch| {
                launch.relay = relay.map(|name| launch.cwd.join(name));
                launch.reach_limit = Duration::ZERO;
            })
            .await;
        let mut seen = session.turn("u1", "first").await;
        seen.extend(session.turn("u2", "second").await);
        let (_, rest) = session.finish().await;
        seen.extend(rest);
        let notes: Vec<_> = pick!(&seen, AgentEvent::PluginsChanged { notes, .. } => notes)
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(notes, [&line], "{relay:?}");
        assert_eq!(turn_ends(&seen).len(), 2);
    }
}

#[tokio::test]
async fn external_agy_cancelling_wisp_calls_skips_a_queued_one_and_stops_the_running_one() {
    let (env, _, _, session) = start_external("ext-tools-cancel", "wisp-tools", None).await;
    let steps = [
        json!({"send": bash(LONG_CALL)}),
        json!({"wait": "acp-started"}),
        json!({"send": bash("printf queued")}),
        json!({"cancel": true}),
        json!({"cancel": true}),
        bash("printf after"),
    ];
    acp_tool_calls(&env.work(), &steps);
    let began = std::time::Instant::now();
    session.send(ClientCommand::send("u1", "run")).await;
    let (_, seen) = finish_turn(session).await;
    let took = began.elapsed();

    let runs = wisp_runs(&seen);
    let commands: Vec<&str> = runs.iter().map(|run| run.0).collect();
    assert_eq!(commands, [LONG_CALL, "printf after"]);
    assert!(took < CANCEL_LIMIT, "{took:?}");
    assert_eq!(runs[0].1, &ToolOutcome::Cancelled);
    assert!(!runs[1].1.is_error(), "{runs:?}");
    let results = fs::read_to_string(env.work().join("acp-tool-results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 1, "{results}");
    assert!(results.contains("after"), "{results}");
    assert!(
        matches!(
            turn_ends(&seen)[..],
            [TurnOutcome::Completed { tool_calls: 2, .. }]
        ),
        "{seen:?}"
    );
}

#[tokio::test]
async fn external_a_running_wisp_call_stops_when_the_prompt_or_its_connection_ends() {
    for close in [false, true] {
        let case = format!("ext-tools-end-{close}");
        let (env, _, _, mut session) = start_external(&case, "wisp-tools", None).await;
        let mut steps = vec![
            json!({"send": bash(LONG_CALL)}),
            json!({"wait": "acp-started"}),
        ];
        if close {
            steps.extend([json!({"close": true}), json!({"wait": "acp-release"})]);
        }
        acp_tool_calls(&env.work(), &steps);
        let began = std::time::Instant::now();
        session.send(ClientCommand::send("u1", "run")).await;
        let is_finished = |e: &AgentEvent| matches!(e, AgentEvent::ToolCallFinished { .. });
        let mut first = session.until(is_finished).await;
        fs::write(env.work().join("acp-release"), "go").unwrap();
        first.extend(session.until(is_turn_end).await);
        let took = began.elapsed();
        acp_tool_calls(&env.work(), &[]);
        let second = session.turn("u2", "again").await;
        let (_, rest) = session.finish().await;

        assert!(took < CANCEL_LIMIT, "{close}: {took:?}");
        assert_eq!(wisp_runs(&first), [(LONG_CALL, &ToolOutcome::Cancelled)]);
        assert!(
            matches!(
                turn_ends(&first)[..],
                [TurnOutcome::Completed { tool_calls: 1, .. }]
            ),
            "{close}: {first:?}"
        );
        assert!(wisp_runs(&second).is_empty(), "{close}: {second:?}");
        assert!(wisp_runs(&rest).is_empty(), "{close}: {rest:?}");
    }
}

#[tokio::test]
async fn external_esc_during_a_wisp_call_stops_it_and_cancels_the_prompt_once() {
    let (env, store, _, mut session) = start_external("ext-tools-esc", "wisp-tools", None).await;
    acp_tool_calls(&env.work(), &[bash(LONG_CALL)]);
    session.send(ClientCommand::send("u1", "run")).await;
    let is_started = |e: &AgentEvent| matches!(e, AgentEvent::ToolCallStarted { .. });
    let mut first = session.until(is_started).await;
    let esc_at = std::time::Instant::now();
    session.send(ClientCommand::Cancel).await;
    first.extend(session.until(is_turn_end).await);
    let took = esc_at.elapsed();
    acp_tool_calls(&env.work(), &[bash("printf again")]);
    let second = session.turn("u2", "again").await;
    let (agent, _) = session.finish().await;

    assert!(took < CANCEL_LIMIT, "{took:?}");
    assert_cancelled(&first);
    assert_eq!(method_frames(&env, "session/cancel").len(), 1);
    assert_eq!(wisp_runs(&first), [(LONG_CALL, &ToolOutcome::Cancelled)]);
    let again = wisp_runs(&second);
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0].0, "printf again");
    assert!(!again[0].1.is_error(), "{again:?}");
    let results = fs::read_to_string(env.work().join("acp-tool-results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 2, "{results}");
    assert_eq!(logged_ends(&store).len(), 2);
    assert_eq!(agent.history().len(), 2);
    assert_eq!(typed(&agent, 0), [text("run"), text("again")]);
}
