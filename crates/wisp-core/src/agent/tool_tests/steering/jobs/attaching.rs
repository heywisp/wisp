use wisp_plugin_api::host::{CallContext, Host};
use wisp_plugin_api::tools::Prepared;
use wisp_plugin_api::types::ToolRun;
use wisp_protocol::log::LogEvent;
use wisp_protocol::{
    AttachInput, AttachItems, AttachKey, AttachKeyCode, AttachRequestEnd, DetachReason, RequestId,
    TermSize,
};
use wisp_tool_text::jobs::{
    attach_asked, attach_expired, attach_nothing_open, attach_process_ended, attach_user_typing,
    attach_window_gone, attach_withdrawn,
};

use super::resumed::{a_box_ends_on_resume, box_letters, reopened};
use super::*;
use crate::agent::processes::MAX_ATTACH_INPUT;
use crate::agent::question::ASK_LIMIT;
use crate::agent::tool_tests::assert_extends;
use crate::agent::view::Leaving;
use crate::plugin::testing::{self, TestTool};
use crate::session::mirror::live_event;
use crate::test_guard::has_ctty;

const VIEW: TermSize = TermSize { cols: 80, rows: 20 };
const SECRET: &str = "hunter2";
const BIG: TermSize = TermSize {
    cols: 132,
    rows: 40,
};
const SILENT: Duration = Duration::from_millis(3500);

fn typed() -> AttachItems {
    AttachItems(vec![
        AttachInput::Text {
            text: SECRET.into(),
        },
        AttachInput::Key {
            key: AttachKey::new(AttachKeyCode::Enter, false, false, false).unwrap(),
        },
    ])
}

pub(super) fn asking(name: &str, plan: Vec<Step>) -> Harness {
    let h = jobs(name, plan, true);
    Harness {
        agent: h.agent.with_user_input(true),
        ..h
    }
}

pub(super) fn logged(h: &Harness) -> String {
    records(&h.store)
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect()
}

pub(super) fn background_terminal(command: &str) -> Step {
    uses(&[call(
        "a",
        "bash",
        json!({"command": command, "tty": true, "run_in_background": true}),
    )])
}

#[tokio::test]
async fn typing_between_turns_reaches_the_program_and_only_a_notice_reaches_the_model() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-idle",
        vec![
            background_terminal("exec cat"),
            done("started"),
            done("noted"),
        ],
        true,
    );
    h.run(vec![steer("go")], 1).await;
    let echoed = |events: &[AgentEvent]| {
        events.iter().any(|e| match e {
            AgentEvent::ProcessOutput { id: 1, text, .. } => text.contains(SECRET),
            _ => false,
        })
    };
    let events = h
        .drive(
            vec![
                ClientCommand::ProcessInput {
                    id: 1,
                    items: typed(),
                },
                ClientCommand::AttachProcess {
                    id: 1,
                    size: Some(VIEW),
                },
                ClientCommand::ProcessInput {
                    id: 1,
                    items: typed(),
                },
                ClientCommand::WindowGone,
                ClientCommand::DetachProcess { id: 1 },
            ],
            nothing,
            |events| {
                echoed(events)
                    && events
                        .iter()
                        .filter(|e| matches!(e, AgentEvent::Rejected { .. }))
                        .count()
                        == 2
            },
            PATIENT,
        )
        .await;
    let refusals: Vec<_> = pick!(
        &events,
        AgentEvent::Rejected { kind, reason, .. } => (kind.clone(), reason.clone())
    );
    assert_eq!(
        refusals,
        [
            (
                Some(RejectKind::NotAttached),
                "you have not taken over process 1".to_owned()
            ),
            (
                Some(RejectKind::NotAttached),
                "you have not taken over process 1".to_owned()
            ),
        ]
    );
    let attached = position(
        &events,
        |e| matches!(e, AgentEvent::ProcessAttached { id: 1, size } if *size == VIEW),
    );
    let detached = position(&events, |e| {
        matches!(
            e,
            AgentEvent::ProcessDetached {
                id: 1,
                reason: DetachReason::Disconnected,
                typed: true,
                ..
            }
        )
    });
    assert!(attached < detached);
    assert!(echoed(&events), "{events:#?}");
    h.run(vec![steer("next")], 1).await;
    let requests = format!("{:?}", h.requests().last());
    assert!(
        requests.contains("You typed into process 1 (the user attached to it)."),
        "{requests}"
    );
    assert!(!requests.contains(SECRET), "{requests}");
    let log = logged(&h);
    assert!(!log.contains(SECRET), "{log}");
    assert!(log.contains("process_attached"), "{log}");
    assert!(log.contains("process_detached"), "{log}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_pipe_process_refuses_attaching() {
    if !have_bash() {
        return;
    }
    let mut h = jobs(
        "attach-pipe",
        vec![
            uses(&[call(
                "a",
                "bash",
                json!({"command": "exec sleep 30", "run_in_background": true}),
            )]),
            done("started"),
        ],
        true,
    );
    h.run(vec![steer("go")], 1).await;
    let events = h
        .idle(vec![ClientCommand::AttachProcess { id: 1, size: None }])
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Rejected { kind: Some(RejectKind::NotATerminal), reason, .. }
                if reason == "process 1 is not a terminal"
        )),
        "{events:#?}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_step_in_request_returns_at_once_and_its_detach_comes_as_a_waking_letter() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "attach-step-in",
        vec![
            background_terminal(
                "printf 'Password: '; stty -echo; read -r x; stty echo; echo got; exec sleep 30",
            ),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "sudo password"}),
            )]),
            done("asked"),
            done("thanks"),
        ],
    );
    let first = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(
        first.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequested { call_id, id: 1, reason }
                if call_id == "b" && reason == "sudo password"
        )),
        "{first:#?}"
    );
    assert!(
        !first
            .iter()
            .any(|e| matches!(e, AgentEvent::AttachRequestClosed { .. })),
        "{first:#?}"
    );
    let result = tool_text(&h, "b");
    assert!(result.contains(&attach_asked(1)), "{result}");
    assert!(result.contains("The request closes by itself after 10 minutes."));
    let later = h
        .idle(vec![
            ClientCommand::AttachProcess { id: 1, size: None },
            ClientCommand::ProcessInput {
                id: 1,
                items: typed(),
            },
            ClientCommand::DetachProcess { id: 1 },
        ])
        .await;
    let events = [first, later].concat();
    let needs = |e: &AgentEvent| {
        matches!(
            e,
            AgentEvent::ProcessNeedsInput { .. } | AgentEvent::ProcessNeedsInputCleared { .. }
        )
    };
    let recorded: Vec<AgentEvent> = log_events(&h.store)
        .iter()
        .filter_map(live_event)
        .filter(needs)
        .collect();
    assert!(!recorded.is_empty(), "{events:#?}");
    assert!(
        recorded.iter().eq(events.iter().filter(|e| needs(e))),
        "{events:#?}"
    );
    let closed = position(&events, |e| {
        matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::Typed }
                if call_id == "b"
        )
    });
    let woken = events
        .iter()
        .rposition(|e| matches!(e, AgentEvent::TurnStarted { .. }))
        .unwrap();
    assert!(closed < woken, "{events:#?}");
    assert_eq!(terminal(&events), 2, "{events:#?}");
    let last = format!("{:?}", h.requests().last());
    assert!(
        last.contains("The user typed into process 1 and detached."),
        "{last}"
    );
    assert!(!last.contains(SECRET), "{last}");
    assert!(!logged(&h).contains(SECRET));
    assert_extends(&h.provider.texts());
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_declined_step_in_request_says_so() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "attach-decline",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            done("ok"),
            done("noted"),
        ],
    );
    let events = h
        .drive(
            vec![steer("go")],
            |e| {
                let mut commands = declining(e);
                if !commands.is_empty() {
                    commands.insert(
                        0,
                        ClientCommand::DeclineAttach {
                            call_id: "nope".into(),
                        },
                    );
                }
                commands
            },
            |events| turns(2)(events) && attach_closed(events),
            PATIENT,
        )
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Rejected { kind: Some(RejectKind::NoAttachRequest), reason, .. }
                if reason == "no take-over request nope is open"
        )),
        "{events:#?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AttachRequestClosed {
            how: AttachRequestEnd::Declined,
            ..
        }
    )));
    let last = format!("{:?}", h.requests().last());
    assert!(
        last.contains("The user declined to type into process 1."),
        "{last}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

fn ctrl_d() -> AttachItems {
    AttachItems(vec![AttachInput::Key {
        key: AttachKey::new(AttachKeyCode::Char { char: 'd' }, false, false, true).unwrap(),
    }])
}

fn text(len: usize) -> AttachItems {
    AttachItems(vec![AttachInput::Text {
        text: "a".repeat(len),
    }])
}

fn attach(id: u32, size: Option<TermSize>) -> ClientCommand {
    ClientCommand::AttachProcess { id, size }
}

fn started_size(events: &[AgentEvent]) -> TermSize {
    events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ProcessStarted { id: 1, size, .. } => *size,
            _ => None,
        })
        .unwrap_or_else(|| panic!("{events:#?}"))
}

fn detached(events: &[AgentEvent]) -> Vec<(DetachReason, TermSize)> {
    pick!(events, AgentEvent::ProcessDetached { reason, size, .. } => (*reason, *size))
}

fn last_text(h: &Harness) -> String {
    let requests = h.requests();
    let last = requests.last().unwrap().last().unwrap();
    last.content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn tool_text(h: &Harness, call_id: &str) -> String {
    h.requests()
        .last()
        .unwrap()
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == call_id => Some(format!("{content:?}")),
            _ => None,
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn an_end_the_user_typed_starts_no_turn_and_its_typed_line_comes_first() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-driven-end",
        vec![
            background_terminal("exec cat"),
            done("started"),
            done("woken"),
            done("noted"),
        ],
        true,
    );
    h.run(vec![steer("go")], 1).await;
    let events = h
        .drive(
            vec![
                attach(1, None),
                ClientCommand::ProcessInput {
                    id: 1,
                    items: ctrl_d(),
                },
            ],
            nothing,
            never,
            SILENT,
        )
        .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ProcessEnded { id: 1, .. })),
        "{events:#?}"
    );
    assert_eq!(detached(&events).len(), 1, "{events:#?}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnStarted { .. })),
        "{events:#?}"
    );
    h.run(vec![steer("next")], 1).await;
    let notice = last_text(&h);
    let typed = notice
        .find("You typed into process 1 (the user attached to it).")
        .unwrap_or_else(|| panic!("{notice}"));
    let ended = notice
        .find("Process 1 (")
        .unwrap_or_else(|| panic!("{notice}"));
    assert!(typed < ended, "{notice}");
}

#[tokio::test]
async fn detaching_gives_the_model_its_size_back() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-size-back",
        vec![background_terminal("exec cat"), done("started")],
        true,
    );
    let first = h.run(vec![steer("go")], 1).await;
    let model = started_size(&first);
    assert_ne!(model, BIG);
    let events = h
        .idle(vec![
            attach(1, Some(BIG)),
            ClientCommand::DetachProcess { id: 1 },
        ])
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ProcessAttached { id: 1, size } if *size == BIG
        )),
        "{events:#?}"
    );
    assert_eq!(detached(&events), [(DetachReason::User, model)]);
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_client_that_goes_away_detaches_and_gives_the_size_back() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-disconnect",
        vec![background_terminal("exec cat"), done("started")],
        false,
    );
    let first = h.run(vec![steer("go")], 1).await;
    let model = started_size(&first);
    h.idle(vec![attach(1, Some(BIG))]).await;
    let (gone, _) = mpsc::channel(1);
    drop(std::mem::replace(&mut h.tx, gone));
    let events = h.idle(Vec::new()).await;
    assert_eq!(detached(&events), [(DetachReason::Disconnected, model)]);
}

#[tokio::test]
async fn typing_more_than_a_mebibyte_at_once_is_refused() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-cap",
        vec![
            background_terminal("stty raw -echo; exec cat > /dev/null"),
            done("started"),
        ],
        true,
    );
    h.run(vec![steer("go")], 1).await;
    let too_large = |events: &[AgentEvent]| {
        events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::Rejected {
                        kind: Some(RejectKind::InputTooLarge),
                        ..
                    }
                )
            })
            .count()
    };
    let events = h
        .idle(vec![
            attach(1, None),
            ClientCommand::ProcessInput {
                id: 1,
                items: text(MAX_ATTACH_INPUT),
            },
        ])
        .await;
    assert_eq!(too_large(&events), 0, "{events:#?}");
    let events = h
        .idle(vec![ClientCommand::ProcessInput {
            id: 1,
            items: text(MAX_ATTACH_INPUT + 1),
        }])
        .await;
    assert_eq!(too_large(&events), 1, "{events:#?}");
    h.idle(vec![
        ClientCommand::DetachProcess { id: 1 },
        ClientCommand::StopProcess { id: 1 },
    ])
    .await;
}

#[tokio::test]
async fn the_model_cannot_type_resize_or_kill_while_the_user_is_attached() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-model-refused",
        vec![
            background_terminal("exec cat"),
            done("started"),
            uses(&[
                call("i", "process", json!({"id": 1, "input": "typed\n"})),
                call(
                    "s",
                    "process",
                    json!({"id": 1, "size": "100x30", "input": "sized\n"}),
                ),
                call("k", "process", json!({"id": 1, "signal": "kill"})),
            ]),
            done("refused"),
        ],
        true,
    );
    let first = h.run(vec![steer("go")], 1).await;
    let model = started_size(&first);
    h.idle(vec![attach(1, None)]).await;
    let events = h.run(vec![steer("try")], 1).await;
    for id in ["i", "s", "k"] {
        let result = tool_text(&h, id);
        assert!(
            result.contains("has the user typing into it"),
            "{id}: {result}"
        );
    }
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::ProcessResized { .. } | AgentEvent::ProcessEnded { .. }
        )),
        "{events:#?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::ProcessOutput { text, .. } if text.contains("typed") || text.contains("sized")
        )),
        "{events:#?}"
    );
    let events = h.idle(vec![ClientCommand::DetachProcess { id: 1 }]).await;
    assert_eq!(detached(&events), [(DetachReason::User, model)]);
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

struct StepIn {
    host: std::sync::OnceLock<Arc<dyn Host>>,
}

impl TestTool for StepIn {
    fn name(&self) -> String {
        "step_in".to_owned()
    }

    fn meta(&self) -> wisp_plugin_api::tools::ToolMeta {
        wisp_plugin_api::tools::ToolMeta {
            asks_user: true,
            ..testing::meta(60_000, None)
        }
    }

    fn attach(&self, host: Arc<dyn Host>) {
        let _ = self.host.set(host);
    }

    fn prepare(&self, input: &str) -> Result<Box<dyn Prepared>, String> {
        Ok(testing::Call::boxed(
            testing::fallback("step_in", input),
            (),
        ))
    }

    fn run<'a>(
        &'a self,
        _call: Box<dyn Prepared>,
        ctx: &'a dyn CallContext,
    ) -> futures::future::BoxFuture<'a, ToolRun> {
        Box::pin(async move {
            let Some(host) = self.host.get() else {
                return ToolRun::failed_to_start("no host");
            };
            let Some(job) = host.adopt(1, ctx) else {
                return ToolRun::failed_to_start("no process");
            };
            let reply = job.ask_attach("a login".to_owned()).await;
            ToolRun::completed().with_result(format!("{reply:?}"))
        })
    }
}

fn stepping_in(name: &str, plan: Vec<Step>) -> Harness {
    let step_in = testing::entry(Arc::new(StepIn {
        host: std::sync::OnceLock::new(),
    }));
    let h = jobs_with(name, plan, true, job_tools().with_entries([step_in]), GRACE);
    Harness {
        agent: h.agent.with_user_input(true),
        ..h
    }
}

#[tokio::test]
async fn a_world_0_1_ask_attach_still_waits_and_a_message_ends_it() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = stepping_in(
        "attach-steer-waiting",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[
                call("w", "bash", json!({"command": "sleep 0.5"})),
                call("b", "step_in", json!({})),
            ])
            .then(steer("wait")),
            done("ok"),
        ],
    );
    let open = |e: &AgentEvent| match e {
        AgentEvent::AttachRequested { .. } => vec![steer("open")],
        _ => Vec::new(),
    };
    let events = h.drive(vec![steer("go")], open, turns(1), PATIENT).await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::Stopped }
                if call_id == "b"
        )),
        "{events:#?}"
    );
    assert!(tool_text(&h, "b").contains("MessageInstead"));
    assert!(!logged(&h).contains("wisp-question-"));
    let last = h.requests().pop().and_then(|mut m| m.pop()).unwrap();
    assert!(
        matches!(
            &last.content[..],
            [
                ..,
                ContentBlock::ToolResult { tool_use_id, .. },
                ContentBlock::Text { text: early },
                ContentBlock::Text { text: open },
                ContentBlock::Text { text: note },
            ] if tool_use_id == "b" && early == "wait" && open == "open" && note == STEER_NOTE
        ),
        "{last:?}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
    let mut h = stepping_in(
        "attach-waiting-declined",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call("b", "step_in", json!({}))]),
            done("ok"),
        ],
    );
    let events = h
        .drive(vec![steer("go")], declining, turns(1), PATIENT)
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::Declined }
                if call_id == "b"
        )),
        "{events:#?}"
    );
    assert!(tool_text(&h, "b").contains("Declined"));
    assert!(!logged(&h).contains("wisp-question-"));
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

fn asked_to_attach(name: &str) -> Harness {
    asking(
        name,
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            done("ok"),
            done("noted"),
        ],
    )
}

fn attach_closed(events: &[AgentEvent]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, AgentEvent::AttachRequestClosed { .. }))
}

fn attach_ended(how: AttachRequestEnd) -> impl Fn(&[AgentEvent]) -> bool {
    move |events| {
        events.iter().any(
            |e| matches!(e, AgentEvent::AttachRequestClosed { how: closed, .. } if *closed == how),
        )
    }
}

#[tokio::test(start_paused = true)]
async fn a_user_attached_to_the_process_is_not_cut_off_at_the_time_limit() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asked_to_attach("attach-limit");
    let tx = h.tx.clone();
    let start = tokio::time::Instant::now();
    let on_ask = move |e: &AgentEvent| {
        if !matches!(e, AgentEvent::AttachRequested { .. }) {
            return Vec::new();
        }
        let tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ASK_LIMIT + Duration::from_secs(60)).await;
            let _ = tx.send(ClientCommand::DetachProcess { id: 1 }).await;
        });
        vec![attach(1, None)]
    };
    let quiet = ASK_LIMIT * 3;
    let events = h
        .drive(
            vec![steer("go")],
            on_ask,
            attach_ended(AttachRequestEnd::AttachedOnly),
            quiet,
        )
        .await;
    assert!(start.elapsed() > ASK_LIMIT, "{:?}", start.elapsed());
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::AttachedOnly }
                if call_id == "b"
        )),
        "{events:#?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed {
                how: AttachRequestEnd::Expired,
                ..
            }
        )),
        "{events:#?}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test(start_paused = true)]
async fn a_take_over_request_closes_at_the_time_limit_unless_the_user_is_attached() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asked_to_attach("attach-time");
    let start = tokio::time::Instant::now();
    let events = h
        .drive(
            vec![steer("go")],
            nothing,
            attach_ended(AttachRequestEnd::Expired),
            ASK_LIMIT * 2,
        )
        .await;
    assert!(start.elapsed() >= ASK_LIMIT, "{:?}", start.elapsed());
    let later = [events, h.idle(Vec::new()).await].concat();
    assert_eq!(terminal(&later), 2, "{later:#?}");
    let last = format!("{:?}", h.requests().last());
    assert!(last.contains(&attach_expired(1)), "{last}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_lost_window_closes_a_step_in_request_for_the_model() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asked_to_attach("attach-window-gone");
    let gone = |e: &AgentEvent| match e {
        AgentEvent::AttachRequested { .. } => vec![ClientCommand::WindowGone],
        _ => Vec::new(),
    };
    let events = h
        .drive(
            vec![steer("go")],
            gone,
            |events| turns(1)(events) && attach_closed(events),
            PATIENT,
        )
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::WindowGone }
                if call_id == "b"
        )),
        "{events:#?}"
    );
    let said = logged(&h);
    assert!(said.contains(&attach_window_gone(1)), "{said}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_takeover_leaves_a_step_in_request_open_unless_the_user_was_attached() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    for attached in [false, true] {
        let mut h = asked_to_attach("attach-takeover");
        let takeover = move |e: &AgentEvent| {
            if matches!(e, AgentEvent::SessionSnapshot { .. }) {
                let call_id = "b".to_owned();
                return vec![ClientCommand::DeclineAttach { call_id }];
            }
            if !matches!(e, AgentEvent::AttachRequested { .. }) {
                return Vec::new();
            }
            let mut commands = Vec::new();
            if attached {
                commands.push(attach(1, None));
            }
            commands.push(ClientCommand::WindowOpened);
            if !attached {
                commands.push(ClientCommand::DescribeSession {
                    request: RequestId(9),
                    tail: false,
                });
            }
            commands
        };
        let events = h
            .drive(
                vec![steer("go")],
                takeover,
                |events| turns(1)(events) && attach_closed(events),
                PATIENT,
            )
            .await;
        let how = if attached {
            AttachRequestEnd::AttachedOnly
        } else {
            AttachRequestEnd::Declined
        };
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::AttachRequestClosed { call_id, how: closed }
                    if call_id == "b" && *closed == how
            )),
            "{events:#?}"
        );
        assert_eq!(resent_attach(&events), !attached, "{events:#?}");
        h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
    }
}

fn resent_attach(events: &[AgentEvent]) -> bool {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::SessionSnapshot { state, .. } => Some(state),
            _ => None,
        })
        .flatten()
        .any(|e| matches!(e, AgentEvent::AttachRequested { id: 1, .. }))
}

#[tokio::test]
async fn an_end_while_asked_closes_the_request_without_anyone_attached() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "attach-ended-asked",
        vec![
            background_terminal("sleep 2"),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            done("ok"),
            done("noted"),
        ],
    );
    let events = h
        .drive(
            vec![steer("go")],
            nothing,
            attach_ended(AttachRequestEnd::ProcessEnded),
            PATIENT,
        )
        .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::ProcessEnded }
                if call_id == "b"
        )),
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ProcessAttached { .. })),
        "{events:#?}"
    );
    let said = logged(&h);
    assert!(said.contains(&attach_process_ended(1, false)), "{said}");
}

#[tokio::test]
async fn withdraw_closes_a_take_over_request_and_is_refused_while_the_user_types() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let withdraw = |id: &str| uses(&[call(id, "process", json!({"id": 1, "withdraw": true}))]);
    let mut h = asking(
        "attach-withdraw",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            withdraw("w"),
            withdraw("w2"),
            done("ok"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(tool_text(&h, "w").contains(&attach_withdrawn(1)));
    assert!(tool_text(&h, "w2").contains(&attach_nothing_open(1)));
    let closed = position(&events, |e| {
        matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::Withdrawn }
                if call_id == "b"
        )
    });
    let finished = position(
        &events,
        |e| matches!(e, AgentEvent::ToolCallFinished { call_id, .. } if call_id == "w"),
    );
    assert!(closed < finished, "{events:#?}");
    assert!(!logged(&h).contains("wisp-question-"));
    let saved = records(&h.store);
    let mut back = reopened("attach-withdraw-back", vec![done("back")], &saved);
    back.run(vec![steer("back")], 1).await;
    assert!(box_letters(&records(&back.store), "b").is_empty());
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
    let mut h = asking(
        "attach-withdraw-typing",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            done("asked"),
            withdraw("w"),
            done("refused"),
            done("noted"),
        ],
    );
    h.run(vec![steer("go")], 1).await;
    h.idle(vec![attach(1, None)]).await;
    let events = h.run(vec![steer("try")], 1).await;
    assert!(tool_text(&h, "w").contains(&attach_user_typing(1)));
    assert!(!attach_closed(&events), "{events:#?}");
    let later = h.idle(vec![ClientCommand::DetachProcess { id: 1 }]).await;
    assert!(
        attach_ended(AttachRequestEnd::AttachedOnly)(&later),
        "{later:#?}"
    );
    assert!(logged(&h).contains("The user attached to process 1 and detached without typing."));
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_withdraw_for_another_process_takes_nothing_back() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let withdraw = |call_id: &str, id: u32| {
        uses(&[call(
            call_id,
            "process",
            json!({"id": id, "withdraw": true}),
        )])
    };
    let mut h = asking(
        "attach-withdraw-other",
        vec![
            background_terminal("exec sleep 30"),
            uses(&[call(
                "a2",
                "bash",
                json!({"command": "exec sleep 30", "tty": true, "run_in_background": true}),
            )]),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            withdraw("w", 2),
            withdraw("w2", 1),
            done("ok"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(tool_text(&h, "w").contains(&attach_nothing_open(2)));
    assert!(tool_text(&h, "w2").contains(&attach_withdrawn(1)));
    let closed = pick!(
        &events,
        AgentEvent::AttachRequestClosed { call_id, how } => (call_id.clone(), *how)
    );
    assert_eq!(closed, [("b".to_owned(), AttachRequestEnd::Withdrawn)]);
    h.idle(vec![
        ClientCommand::StopProcess { id: 1 },
        ClientCommand::StopProcess { id: 2 },
    ])
    .await;
}

#[tokio::test]
async fn esc_and_wisp_ending_close_a_take_over_request_without_waking_the_agent() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asked_to_attach("attach-esc-quiet");
    h.run(vec![steer("go")], 1).await;
    let events = h.idle(vec![ClientCommand::Cancel]).await;
    assert!(
        attach_ended(AttachRequestEnd::Stopped)(&events),
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnStarted { .. })),
        "{events:#?}"
    );
    h.run(vec![steer("next")], 1).await;
    let said = format!("{:?}", h.requests().last());
    assert!(
        said.contains(&wisp_tool_text::jobs::attach_closed(1)),
        "{said}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;

    let mut h = asked_to_attach("attach-ending-quiet");
    h.run(vec![steer("go")], 1).await;
    let saved = records(&h.store);
    let opened = saved
        .iter()
        .position(|r| matches!(&r.event, LogEvent::ProcessBoxOpened(open) if open.call_id == "b"))
        .unwrap();
    let killed = &saved[..=opened];
    assert!(!killed.iter().any(|r| matches!(
        &r.event,
        LogEvent::ToolCallFinished { call_id, .. } if call_id == "b"
    )));
    let provider_steps = killed
        .iter()
        .filter(|r| matches!(r.event, LogEvent::StepEnded { .. }))
        .count();
    let cut_request = &h.provider.texts()[provider_steps - 1];
    let (sender, mut shown) = mpsc::channel(16);
    h.agent.window_left(&sender, Leaving::Ending).await;
    let mut events = Vec::new();
    while let Ok(event) = shown.try_recv() {
        events.push(event);
    }
    assert!(
        attach_ended(AttachRequestEnd::Interrupted)(&events),
        "{events:#?}"
    );
    a_box_ends_on_resume(
        killed,
        Some(cut_request),
        &records(&h.store),
        &wisp_tool_text::jobs::attach_interrupted(1),
    )
    .await;
    h.run(vec![steer("next")], 1).await;
    let said = format!("{:?}", h.requests().last());
    assert!(
        said.contains(&wisp_tool_text::jobs::attach_interrupted(1)),
        "{said}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_declined_request_lets_the_time_limit_run_again() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "attach-limit-resumes",
        vec![
            uses(&[call(
                "a",
                "bash",
                json!({"command": "exec sleep 30", "tty": true, "run_in_background": true, "timeout_ms": 2500}),
            )]),
            uses(&[call(
                "b",
                "process",
                json!({"id": 1, "ask_user_to_attach": "a login"}),
            )]),
            done("ok"),
            done("woken"),
        ],
    );
    h.drive(vec![steer("go")], declining, turns(1), PATIENT)
        .await;
    let ended = |events: &[AgentEvent]| {
        events.iter().any(|e| {
            matches!(
                e,
                AgentEvent::ProcessEnded {
                    id: 1,
                    end: ProcessEnd::Stopped {
                        by: StoppedBy::TimeLimit { .. }
                    },
                    ..
                }
            )
        })
    };
    let events = h.drive(Vec::new(), nothing, ended, PATIENT).await;
    assert!(ended(&events), "{events:#?}");
}

#[tokio::test]
async fn a_client_that_goes_away_mid_turn_detaches_before_the_turn_ends() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-disconnect-turn",
        vec![
            background_terminal("exec cat"),
            done("started"),
            uses(&[call("w", "bash", json!({"command": "sleep 5"}))]),
            done("late"),
        ],
        false,
    );
    h.run(vec![steer("go")], 1).await;
    h.idle(vec![attach(1, Some(BIG))]).await;
    h.tx.try_send(steer("next")).unwrap();
    let (gone, _) = mpsc::channel(1);
    drop(std::mem::replace(&mut h.tx, gone));
    let events = h.drive(Vec::new(), nothing, never, PATIENT).await;
    let detached = position(&events, |e| {
        matches!(
            e,
            AgentEvent::ProcessDetached {
                reason: DetachReason::Disconnected,
                ..
            }
        )
    });
    let ended = position(&events, |e| matches!(e, AgentEvent::TurnEnded { .. }));
    assert!(detached < ended, "{events:#?}");
}

const TYPED_LINE: &str = "You typed into process 1 (the user attached to it).";

fn typed_heard(records: &[wisp_protocol::log::LogRecord]) -> Vec<u32> {
    records
        .iter()
        .filter_map(|r| match &r.event {
            wisp_protocol::log::LogEvent::ProcessHeard { typed, .. } => Some(typed.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test]
async fn a_typed_line_never_heard_before_a_quit_is_told_after_the_resume_once() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = jobs(
        "attach-resume",
        vec![background_terminal("exec cat"), done("started")],
        true,
    );
    h.run(vec![steer("go")], 1).await;
    h.idle(vec![
        ClientCommand::AttachProcess {
            id: 1,
            size: Some(VIEW),
        },
        ClientCommand::ProcessInput {
            id: 1,
            items: typed(),
        },
        ClientCommand::DetachProcess { id: 1 },
        ClientCommand::StopProcess { id: 1 },
    ])
    .await;
    let earlier = records(&h.store);
    assert!(typed_heard(&earlier).is_empty());

    let mut back = super::resumed::reopened("attach-resume-2", vec![done("noted")], &earlier);
    back.run(vec![steer("next")], 1).await;
    let requests = format!("{:?}", back.requests().last());
    assert!(requests.contains(TYPED_LINE), "{requests}");
    assert!(!requests.contains(SECRET), "{requests}");
    let after = records(&back.store);
    assert_eq!(typed_heard(&after), [1]);

    let mut again = super::resumed::reopened("attach-resume-3", vec![done("quiet")], &after);
    again.run(vec![steer("later")], 1).await;
    let requests = format!("{:?}", again.requests().last());
    assert_eq!(requests.matches(TYPED_LINE).count(), 1, "{requests}");

    let mut answered = earlier.clone();
    for record in &mut answered {
        if let wisp_protocol::log::LogEvent::ProcessDetached { answered, .. } = &mut record.event {
            *answered = true;
        }
    }
    let mut asked = super::resumed::reopened("attach-resume-4", vec![done("asked")], &answered);
    asked.run(vec![steer("next")], 1).await;
    let requests = format!("{:?}", asked.requests().last());
    assert!(!requests.contains(TYPED_LINE), "{requests}");
}
