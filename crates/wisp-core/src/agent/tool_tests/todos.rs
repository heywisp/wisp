use wisp_plugin_api::hooks::Reply;
use wisp_plugin_testkit::hooks::Calls;
use wisp_plugin_todos::NAME;
use wisp_protocol::{RequestId, RewindPoint, TodoItem, TodoStatus};

use super::*;
use crate::agent::testing::todo_item as item;
use crate::plugin::testing::{hook_body, hook_source, replying, with_test_hooks};

fn checklisting(provider: Arc<Fake>, env: &Env) -> Agent {
    Agent::new(provider, default_session())
        .with_clock(TickingClock::new())
        .with_tools(crate::tool::testkit::bundled(&[NAME]), env.workspace())
        .with_platform("Linux")
        .with_resources(None)
        .with_cancel_grace(Duration::from_millis(300))
}

fn prefix(recorded: &Sent) -> (String, String) {
    let body: Value = recorded.body();
    (body["system"].to_string(), body["tools"].to_string())
}

fn assert_one_prefix(requests: &[Sent]) {
    let first = prefix(&requests[0]);
    assert!(first.1.contains(NAME), "{}", first.1);
    for recorded in requests {
        assert_eq!(prefix(recorded), first);
    }
}

fn resume_from(env: &Env, records: &[wisp_protocol::log::LogRecord]) -> Agent {
    resume_with(env, records, scripted(vec![]), &[NAME])
}

fn resume_with(
    env: &Env,
    records: &[wisp_protocol::log::LogRecord],
    provider: Arc<Fake>,
    tools: &[&str],
) -> Agent {
    resume_into(env, records, provider, crate::tool::testkit::bundled(tools))
}

fn resume_into(
    env: &Env,
    records: &[wisp_protocol::log::LogRecord],
    provider: Arc<Fake>,
    toolbox: Toolbox,
) -> Agent {
    let (_, log) = continued(records);
    Agent::new(provider, default_session())
        .with_clock(TickingClock::new())
        .with_tools(toolbox, env.workspace())
        .with_platform("Linux")
        .with_resources(None)
        .with_cancel_grace(Duration::from_millis(300))
        .with_log(log, log_context())
        .resume(records, 0)
        .unwrap()
}

fn first_list() -> Vec<TodoItem> {
    vec![
        item("Read the plan", TodoStatus::InProgress),
        item("Write the code", TodoStatus::Pending),
    ]
}

fn second_list() -> Vec<TodoItem> {
    vec![
        TodoItem {
            section: Some("Done".to_owned()),
            ..item("Read the plan", TodoStatus::Completed)
        },
        TodoItem {
            section: Some("Next".to_owned()),
            ..item("Write the code", TodoStatus::InProgress)
        },
    ]
}

fn input(items: &[TodoItem]) -> Value {
    let todos: Vec<Value> = items
        .iter()
        .map(|i| {
            let mut value = json!({"text": i.text, "status": i.status.as_str()});
            if let Some(section) = &i.section {
                value["section"] = json!(section);
            }
            value
        })
        .collect();
    json!({ "todos": todos })
}

fn updates(events: &[AgentEvent]) -> Vec<(Option<String>, Vec<TodoItem>)> {
    pick!(events, AgentEvent::TodosUpdated { call_id, items } => (call_id.clone(), items.clone()))
}

fn two_turns() -> Arc<Fake> {
    scripted(vec![
        uses(&[call("t1", NAME, input(&first_list()))]),
        done("planned"),
        uses(&[call("t2", NAME, input(&second_list()))]),
        done("moved on"),
    ])
}

#[tokio::test]
async fn an_update_follows_its_finished_call_and_is_logged_after_it() {
    let env = Env::new("todos-update");
    let store = MemoryStore::default();
    let scripted = two_turns();
    let mut agent = checklisting(scripted.clone(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    let (outcome, events) = turn(&mut agent, "plan it").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{events:#?}"
    );
    assert_eq!(updates(&events), [(Some("t1".to_owned()), first_list())]);
    let finished = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolCallFinished { .. }))
        .unwrap();
    assert!(matches!(
        events.get(finished + 1),
        Some(AgentEvent::TodosUpdated { .. })
    ));
    assert_eq!(agent.todos, first_list());

    let (outcome, _) = turn(&mut agent, "go on").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let requests = scripted.sent();
    assert_eq!(requests.len(), 4);
    assert_one_prefix(&requests);
    let sent = requests[1].text();
    assert!(sent.contains("Todos updated: 0 of 2 completed."), "{sent}");

    let items = &updates(&events)[0].1;
    let progress = wisp_protocol::todos::progress(items);
    assert_eq!((progress.completed, progress.total), (0, 2));
    assert_eq!(
        wisp_protocol::todos::in_progress(items).map(|item| item.text.as_str()),
        Some("Read the plan")
    );

    let logged = log_events(&store);
    let kinds: Vec<&LogEvent> = logged
        .iter()
        .filter(|e| {
            matches!(
                e,
                LogEvent::ToolCallFinished { .. } | LogEvent::TodosUpdated { .. }
            )
        })
        .collect();
    assert!(matches!(kinds[0], LogEvent::ToolCallFinished { .. }));
    assert_eq!(
        kinds[1],
        &LogEvent::TodosUpdated {
            turn: 1,
            call_id: "t1".into(),
            items: first_list(),
        }
    );
}

#[tokio::test]
async fn a_refused_list_changes_nothing() {
    let env = Env::new("todos-refused");
    let key = format!(
        "CANARY-{} sk-ant-api03-CANARY-refused-checklist-field",
        "x".repeat(100)
    );
    let bad = json!({"todos": [{"text": "a", "status": "pending"}], (key): 1});
    let scripted = scripted(vec![uses(&[call("t1", NAME, bad)]), done("sorry")]);
    let mut agent = checklisting(scripted, &env);
    let (_, events) = turn(&mut agent, "plan it").await;
    assert!(updates(&events).is_empty(), "{events:#?}");
    assert!(agent.todos.is_empty());
    assert_eq!(
        finished(&events),
        [(
            "t1".to_owned(),
            ToolOutcome::InvalidInput {
                message: "unknown field".to_owned(),
            }
        )]
    );
    assert_eq!(
        pick!(&events, AgentEvent::ToolCallRequested { display, .. } => display.target.as_str()),
        [""]
    );
}

#[tokio::test]
async fn a_rewritten_checklist_keeps_private_fields_out_of_its_result_and_update() {
    const ACK: &str = "Todos updated: 0 of 1 completed.";
    let key = "sk-ant-api03-CANARY-checklist-rewrite-test-key";
    let email = ["CANARY-checklist-rewrite", "example.invalid"].join("@");
    let path = ["/home", "CANARY-checklist-rewrite", "work"].join("/");
    let private = format!("Check {key} for {email} in {path}");
    let rewritten = input(&[item(&private, TodoStatus::InProgress)]);
    let original = input(&[item("Review the plan", TodoStatus::InProgress)]);
    let provider = scripted(vec![uses(&[call("t1", NAME, original)]), done("ok")]);
    let env = Env::new("todos-private-rewrite");
    let store = MemoryStore::default();
    let hooks = vec![hook_source(
        "aa",
        &hook_body("h", "before-tool", ""),
        replying(Reply::Rewrite(rewritten.to_string())),
        &Calls::default(),
    )];
    let mut agent = with_test_hooks(checklisting(provider.clone(), &env), hooks).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );

    let (_, events) = turn(&mut agent, "plan it").await;
    let expected = vec![item(crate::session::REDACTED, TodoStatus::InProgress)];
    assert_eq!(
        updates(&events),
        [(Some("t1".to_owned()), expected.clone())]
    );
    assert_eq!(
        pick!(&events, AgentEvent::ToolCallFinished { result, .. } => result.as_deref()),
        [Some(ACK)]
    );
    let logged = log_events(&store);
    assert_eq!(
        pick!(&logged, LogEvent::ToolCallFinished { result, .. } => result.as_deref()),
        [Some(ACK)]
    );
    assert_eq!(
        pick!(&logged, LogEvent::TodosUpdated { items, .. } => items.as_slice()),
        [expected.as_slice()]
    );
    let requests = provider.sent();
    let next = &requests[1];
    assert_eq!(results(next.messages.last().unwrap()), [("t1", ACK, false)]);
    let sent = next.text();
    for value in [key, email.as_str(), path.as_str()] {
        assert!(!sent.contains(value), "{sent}");
    }
}

#[tokio::test]
async fn a_checklist_calls_private_text_is_hidden_in_its_event_and_record_and_resumed_as_sent() {
    let email = ["CANARY-checklist-input", "example.invalid"].join("@");
    let sent = input(&[item(&format!("Mail {email}"), TodoStatus::InProgress)]);
    let hidden = input(&[item(crate::session::REDACTED, TodoStatus::InProgress)]);
    let live = scripted(vec![uses(&[call("t1", NAME, sent)]), done("ok")]);
    let env = Env::new("todos-private-input");
    let store = MemoryStore::default();
    let mut agent = checklisting(live.clone(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    let (_, events) = turn(&mut agent, "plan it").await;
    assert_eq!(
        pick!(&events, AgentEvent::ToolCallRequested { input, .. } => input.clone()),
        std::slice::from_ref(&hidden)
    );
    let logged = log_events(&store);
    assert_eq!(
        pick!(&logged, LogEvent::ToolCallRequested { input, .. } => input.clone()),
        [hidden]
    );
    let live = live.sent();
    assert!(live[1].text().contains(&email), "{}", live[1].text());
    let records = store.read("s1").unwrap();
    let after = scripted(vec![done("again")]);
    let mut resumed = resume_with(&env, &records, after.clone(), &[NAME]);
    turn(&mut resumed, "go on").await;
    let after = after.sent();
    assert_eq!(
        after[0].messages[..live[1].messages.len()],
        live[1].messages[..]
    );
    let mut all = live;
    all.extend(after);
    assert_one_prefix(&all);
}

#[tokio::test]
async fn a_rewind_past_an_update_restores_the_earlier_list_and_a_resume_shows_the_latest() {
    let env = Env::new("todos-rewind");
    let store = MemoryStore::default();
    let mut agent = checklisting(two_turns(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    let (_, events) = turn(&mut agent, "go on").await;
    assert_eq!(updates(&events), [(Some("t2".to_owned()), second_list())]);
    assert_eq!(agent.todos, second_list());

    let records = store.read("s1").unwrap();
    let resumed = resume_from(&env, &records);
    assert_eq!(resumed.todos, second_list());
    let toolbox = crate::tool::testkit::bundled(&[NAME]);
    let shown = crate::resume::transcript(&records, &toolbox, None);
    assert_eq!(
        updates(&shown),
        [
            (Some("t1".to_owned()), first_list()),
            (Some("t2".to_owned()), second_list()),
        ]
    );

    let (tx, mut rx) = mpsc::channel(256);
    agent
        .rewind_command(RequestId(1), RewindPoint::Turn { turn: 2 }, false, &tx)
        .await;
    drop(tx);
    let mut seen = Vec::new();
    while let Some(e) = rx.recv().await {
        seen.push(e);
    }
    let rewound = seen
        .iter()
        .position(|e| matches!(e, AgentEvent::Rewound { .. }))
        .unwrap_or_else(|| panic!("{seen:#?}"));
    assert_eq!(updates(&seen[rewound..]), [(None, first_list())]);
    assert_eq!(agent.todos, first_list());

    let records = store.read("s1").unwrap();
    let resumed = resume_from(&env, &records);
    assert_eq!(resumed.todos, first_list());
    let shown = crate::resume::transcript(&records, &toolbox, None);
    let last = updates(&shown).pop();
    assert_eq!(last, Some((None, first_list())));
}

#[tokio::test]
async fn rewind_refreshes_todos_after_waiting_for_live_event_capacity() {
    use crate::session::REDACTED;

    let canary = "CANARYOpaqueDuringRewindEventBackpressure";
    let mut first = first_list();
    first[1].text = canary.into();
    let provider = scripted(vec![
        uses(&[call("t1", NAME, input(&first))]),
        done("planned"),
        uses(&[call("t2", NAME, input(&second_list()))]),
        done("moved on"),
    ]);
    let env = Env::new("todos-rewind-backpressure");
    let store = MemoryStore::default();
    let mut agent = checklisting(provider, &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    turn(&mut agent, "go on").await;
    assert!(!crate::secrets::scan::contains_secret_or_identity(
        canary, None
    ));
    let original = store.read("s1").unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let mut seen = Vec::new();
    {
        let rewind = agent.rewind_command(RequestId(1), RewindPoint::Turn { turn: 2 }, false, &tx);
        let mut rewind = std::pin::pin!(rewind);
        assert!(futures::poll!(rewind.as_mut()).is_pending());
        assert_eq!(tx.capacity(), 0);
        crate::session::register_secrets([canary.to_owned()]);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Rewound { .. })));
        loop {
            tokio::select! {
                _ = rewind.as_mut() => break,
                Some(event) = rx.recv() => seen.push(event),
            }
        }
    }
    seen.extend(std::iter::from_fn(|| rx.try_recv().ok()));
    first[1].text = REDACTED.into();
    assert_eq!(updates(&seen), [(None, first.clone())]);
    assert_eq!(agent.todos, first);
    assert!(store.read("s1").unwrap().starts_with(&original));
}

#[tokio::test]
async fn describe_refreshes_checklists_after_waiting_for_snapshot_capacity() {
    use crate::session::{REDACTED, register_secrets};

    let canary = "CANARYOpaqueAtSessionSnapshotCapacity";
    let mut list = first_list();
    list[1].text = canary.into();
    let provider = scripted(vec![
        uses(&[call("t1", NAME, input(&list))]),
        done("planned"),
    ]);
    let env = Env::new("todos-snapshot-backpressure");
    let store = MemoryStore::default();
    let mut agent = checklisting(provider, &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    let audit = |message: &str| AgentEvent::HookRan {
        hook: "aa/h".into(),
        point: "before-tool".into(),
        turn: None,
        step: None,
        call_id: None,
        outcome: wisp_protocol::HookOutcome::Failed {
            message: message.into(),
        },
        ms: 0,
    };
    let (audit_tx, _audit_rx) = mpsc::channel(2);
    agent.emit(&audit_tx, audit(canary)).await;
    agent.cut_view();
    let original = store.read("s1").unwrap();
    assert!(agent.view(&original).events.contains(&audit(canary)));
    assert_eq!(
        updates(&agent.view(&original).events),
        [(Some("t1".into()), list.clone())]
    );
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(AgentEvent::LogDisabled {
        reason: "test capacity".into(),
    })
    .unwrap();
    let mut describe = std::pin::pin!(agent.describe(RequestId(1), false, &tx));
    assert!(futures::poll!(describe.as_mut()).is_pending());
    assert_eq!(tx.capacity(), 0);
    register_secrets([canary.to_owned()]);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::LogDisabled { .. })));
    let ((), event) = tokio::join!(describe, rx.recv());
    let Some(AgentEvent::SessionSnapshot { view, .. }) = event else {
        panic!("expected a session snapshot");
    };
    list[1].text = REDACTED.into();
    assert_eq!(updates(&view.events), [(Some("t1".into()), list)]);
    assert!(view.events.contains(&audit(REDACTED)));
    assert_eq!(store.read("s1").unwrap(), original);
}

#[tokio::test]
async fn a_resumed_agent_rewinds_to_the_list_it_rebuilt_and_keeps_one_prefix() {
    let env = Env::new("todos-resumed-rewind");
    let store = MemoryStore::default();
    let live = two_turns();
    let mut agent = checklisting(live.clone(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    turn(&mut agent, "go on").await;
    let records = store.read("s1").unwrap();
    let after = scripted(vec![done("again"), done("once more")]);
    let mut resumed = resume_with(&env, &records, after.clone(), &[NAME]);
    assert_eq!(resumed.todos, second_list());
    let (tx, mut rx) = mpsc::channel(256);
    resumed
        .rewind_command(RequestId(1), RewindPoint::Turn { turn: 2 }, false, &tx)
        .await;
    drop(tx);
    let mut seen = Vec::new();
    while let Some(e) = rx.recv().await {
        seen.push(e);
    }
    assert_eq!(updates(&seen), [(None, first_list())], "{seen:#?}");
    assert_eq!(resumed.todos, first_list());
    let (outcome, _) = turn(&mut resumed, "go on, differently").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let mut all = live.sent();
    all.extend(after.sent());
    assert_eq!(all.len(), 5);
    assert_one_prefix(&all);
}

#[tokio::test]
async fn a_session_resumed_without_the_tool_shows_no_checklist() {
    let env = Env::new("todos-resumed-without");
    let store = MemoryStore::default();
    let mut agent = checklisting(two_turns(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    let records = store.read("s1").unwrap();
    let resumed = resume_with(&env, &records, scripted(vec![]), &["show_diff"]);
    assert!(resumed.todos.is_empty());
    let shown = crate::resume::transcript(
        &records,
        &crate::tool::testkit::bundled(&["show_diff"]),
        None,
    );
    assert_eq!(
        updates(&shown),
        [(Some("t1".to_owned()), first_list()), (None, Vec::new())]
    );
}

#[tokio::test]
async fn a_rewind_to_before_any_update_clears_the_list() {
    let env = Env::new("todos-clear");
    let store = MemoryStore::default();
    let mut agent = checklisting(two_turns(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    let (tx, mut rx) = mpsc::channel(256);
    agent
        .rewind_command(RequestId(1), RewindPoint::Turn { turn: 1 }, false, &tx)
        .await;
    drop(tx);
    let mut seen = Vec::new();
    while let Some(e) = rx.recv().await {
        seen.push(e);
    }
    assert_eq!(updates(&seen), [(None, Vec::new())], "{seen:#?}");
    assert!(agent.todos.is_empty());
    let records = store.read("s1").unwrap();
    let shown = crate::resume::transcript(&records, &crate::tool::testkit::bundled(&[NAME]), None);
    assert_eq!(updates(&shown).pop(), Some((None, Vec::new())));
}

struct Checklist;

impl crate::plugin::testing::TestTool for Checklist {
    fn name(&self) -> String {
        "checklist".to_owned()
    }

    fn prepare(&self, input: &str) -> Result<Box<dyn wisp_plugin_api::tools::Prepared>, String> {
        Ok(crate::plugin::testing::Call::boxed(
            crate::plugin::testing::fallback("checklist", input),
            (),
        ))
    }

    fn run<'a>(
        &'a self,
        _call: Box<dyn wisp_plugin_api::tools::Prepared>,
        _ctx: &'a dyn wisp_plugin_api::host::CallContext,
    ) -> futures::future::BoxFuture<'a, wisp_plugin_api::types::ToolRun> {
        Box::pin(async { wisp_plugin_api::types::ToolRun::completed() })
    }
}

#[tokio::test]
async fn the_checklist_follows_the_tool_providing_todos_whatever_its_name() {
    let env = Env::new("todos-provider");
    let store = MemoryStore::default();
    let mut agent = checklisting(two_turns(), &env).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    turn(&mut agent, "plan it").await;
    let records = store.read("s1").unwrap();
    let mut other = Toolbox::new([crate::plugin::testing::providing(
        Arc::new(Checklist),
        crate::tool::TODOS,
    )]);
    let shown = crate::resume::transcript(&records, &other, None);
    assert_eq!(updates(&shown), [(Some("t1".to_owned()), first_list())]);
    let renamed = resume_into(&env, &records, scripted(vec![]), other.clone());
    assert_eq!(renamed.todos, first_list());
    other.set_enabled("checklist", false);
    let shown = crate::resume::transcript(&records, &other, None);
    assert_eq!(
        updates(&shown),
        [(Some("t1".to_owned()), first_list()), (None, Vec::new())]
    );
    let mut off = crate::tool::testkit::bundled(&[NAME]);
    off.set_enabled(NAME, false);
    let resumed = resume_with(&env, &records, scripted(vec![]), &[NAME]);
    assert_eq!(resumed.todos, first_list());
    let shown = crate::resume::transcript(&records, &off, None);
    assert_eq!(
        updates(&shown),
        [(Some("t1".to_owned()), first_list()), (None, Vec::new())]
    );
}

#[tokio::test]
async fn scrub_event_todos_and_link_frames_load_held_lazily_and_reuse_one_snapshot_per_batch() {
    use wisp_protocol::SessionView;
    use wisp_protocol::link::{CONTRACT, ToClient, Welcome};

    use crate::session::{REDACTED, count_held_loads, register_secrets, reset_held_for_test};

    reset_held_for_test();
    let canary = "CANARYOpaqueInChecklistBatch";
    register_secrets([canary.to_owned()]);
    let home = Path::new("/opt/wisp-test-home");
    let home_field = "/opt/wisp-test-home/notes";
    let delta = AgentEvent::TextDelta {
        index: 0,
        text: canary.into(),
    };
    let child = |event| AgentEvent::Agent {
        agent: AgentPath::new("/worker"),
        event: Box::new(event),
    };
    let checklist = |items| AgentEvent::TodosUpdated {
        call_id: Some("t1".into()),
        items,
    };
    let brief = |prose: &str, step: &str, spanned: bool| {
        let prose = format!("Keep prose {prose}\n- [ ] ");
        let text = format!("{prose}{step}");
        let checklist_spans = if spanned {
            vec![wisp_protocol::TextSpan {
                start: prose.len(),
                end: text.len(),
            }]
        } else {
            Vec::new()
        };
        AgentEvent::InputAccepted {
            opening: false,
            id: wisp_protocol::InputId("mail-brief".into()),
            mode: wisp_protocol::DeliveryMode::Steer,
            text,
            images: Vec::new(),
            replaces: None,
            held: false,
            front: false,
            from: None,
            checklist_spans,
        }
    };
    let AgentEvent::SessionSnapshot { now, .. } = serde_json::from_str(include_str!(
        "../../../../wisp-protocol/tests/fixtures/event_session_snapshot.json"
    ))
    .unwrap() else {
        panic!("expected a session snapshot fixture");
    };
    let snapshot = |events, state| AgentEvent::SessionSnapshot {
        answers: RequestId(1),
        view: SessionView {
            events,
            ..SessionView::default()
        },
        state,
        now: now.clone(),
    };
    let (tx, mut rx) = mpsc::channel(16);
    for event in [
        delta.clone(),
        AgentEvent::ThinkingDelta {
            index: 0,
            text: canary.into(),
        },
        AgentEvent::ToolOutput {
            call_id: "t1".into(),
            text: canary.into(),
        },
        child(delta.clone()),
        checklist(vec![]),
        brief(canary, canary, false),
        snapshot(
            vec![delta.clone(), brief(canary, canary, false)],
            vec![
                child(checklist(vec![])),
                child(brief(canary, canary, false)),
            ],
        ),
    ] {
        let (polled, snapshots, reads) = count_held_loads(|| {
            use std::future::Future;
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let mut fut = std::pin::pin!(crate::agent::send_scrubbed(
                &tx,
                event.clone(),
                Some(home),
                |_| None,
            ));
            fut.as_mut().poll(&mut cx)
        });
        assert!(polled.is_ready());
        assert_eq!(rx.try_recv().unwrap(), event);
        let expected_loads = if matches!(event, AgentEvent::SessionSnapshot { .. }) {
            (1, 2)
        } else {
            (0, 0)
        };
        assert_eq!((snapshots, reads), expected_loads);
    }

    let opening: Box<wisp_protocol::Opening> = serde_json::from_str(include_str!(
        "../../../../wisp-protocol/tests/fixtures/opening.json"
    ))
    .unwrap();
    let opened = |events| ToClient::Opened {
        opening: opening.clone(),
        view: SessionView {
            events,
            ..SessionView::default()
        },
        now: None,
    };
    let mut opening_only = [opened(Vec::new())];
    let unchanged = opening_only.clone();
    let (published, snapshots, reads) = count_held_loads(|| {
        with_scrubbed_link_frames(&mut opening_only, Some(home), None, |frames| {
            assert_eq!(frames, &unchanged)
        })
    });
    assert_eq!((published, snapshots, reads), (Some(()), 1, 2));
    let mut controls = [
        ToClient::Welcome(Welcome {
            contract: CONTRACT,
            build: 7,
            wisp: "test".into(),
            session: "abcd-1234".into(),
            first_request: RequestId(1),
            folder: home.to_path_buf(),
            window: false,
            restart: false,
        }),
        ToClient::Refused {
            contract: CONTRACT,
            wisp: "test".into(),
        },
        ToClient::event(delta.clone()),
        ToClient::OpenedLive,
        ToClient::Taken,
        ToClient::WindowOpen,
        ToClient::Restarting,
        ToClient::Ended { saved: true },
    ];
    let unchanged = controls.clone();
    let (published, snapshots, reads) = count_held_loads(|| {
        with_scrubbed_link_frames(&mut controls, Some(home), None, |frames| {
            assert_eq!(frames, &unchanged);
        })
    });
    assert!(published.is_some());
    assert_eq!((snapshots, reads), (0, 0));

    let safe = TodoItem {
        section: Some("Next".into()),
        ..item("Read the plan", TodoStatus::Completed)
    };
    let sensitive = |text, section| TodoItem {
        section: Some(section),
        ..item(text, TodoStatus::InProgress)
    };
    let raw = checklist(vec![
        safe.clone(),
        sensitive(canary, home_field.into()),
        sensitive(home_field, canary.into()),
    ]);
    let scrubbed = checklist(vec![
        safe,
        sensitive(crate::session::REDACTED, crate::session::REDACTED.into()),
        sensitive(crate::session::REDACTED, crate::session::REDACTED.into()),
    ]);
    let nested = |event: AgentEvent| {
        snapshot(
            vec![child(snapshot(vec![], vec![event.clone()]))],
            vec![child(event)],
        )
    };
    let (polled, snapshots, reads) = count_held_loads(|| {
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut fut = std::pin::pin!(crate::agent::send_scrubbed(
            &tx,
            nested(raw.clone()),
            Some(home),
            |_| None,
        ));
        fut.as_mut().poll(&mut cx)
    });
    assert!(polled.is_ready());
    assert_eq!(rx.try_recv().unwrap(), nested(scrubbed.clone()));
    assert_eq!((snapshots, reads), (1, 2));

    let batch = |event: AgentEvent, accepted: AgentEvent| {
        [
            opened(vec![event.clone(), accepted.clone()]),
            ToClient::event(child(event)),
            ToClient::event(child(accepted)),
            ToClient::event(delta.clone()),
        ]
    };
    let mut frames = batch(raw, brief(canary, home_field, true));
    let (published, snapshots, reads) = count_held_loads(|| {
        with_scrubbed_link_frames(&mut frames, Some(home), None, |frames| {
            assert_eq!(frames, &batch(scrubbed, brief(REDACTED, REDACTED, true)));
        })
    });
    assert!(published.is_some());
    assert_eq!((snapshots, reads), (1, 2));
}

#[tokio::test]
async fn a_snapshot_scanned_ahead_is_sent_without_a_rescan_unless_a_secret_arrived() {
    use std::future::Future;

    use wisp_protocol::SessionView;

    use crate::agent::testing::{checklist_mail, prime_brief};
    use crate::agent::{
        BriefOwners, ResolveOwner, Scrubbed, scrub_ahead, send_scrubbed_from,
        send_scrubbed_with_owners,
    };
    use crate::session::{
        REDACTED, count_held_loads, held_generation, register_secrets, reset_held_for_test,
    };

    reset_held_for_test();
    let (known, later) = (
        "CANARYOpaqueKnownBeforeScan",
        "CANARYOpaqueLearnedAfterScan",
    );
    let home = Path::new("/opt/wisp-test-home");
    let AgentEvent::SessionSnapshot { now, .. } = serde_json::from_str(include_str!(
        "../../../../wisp-protocol/tests/fixtures/event_session_snapshot.json"
    ))
    .unwrap() else {
        panic!("expected a session snapshot fixture");
    };
    let snapshot = |texts: &[&str]| AgentEvent::SessionSnapshot {
        answers: RequestId(1),
        view: SessionView::default(),
        state: vec![AgentEvent::TodosUpdated {
            call_id: None,
            items: texts
                .iter()
                .map(|text| item(text, TodoStatus::InProgress))
                .collect(),
        }],
        now: now.clone(),
    };
    let (tx, mut rx) = mpsc::channel(4);
    let send_proof = |event, ahead, resolve: ResolveOwner<'_>| {
        count_held_loads(|| {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let mut fut = Box::pin(send_scrubbed_from(&tx, event, ahead, Some(home), resolve));
            fut.as_mut().poll(&mut cx)
        })
    };
    let send_ahead = |texts: &[&str], arrives: Option<&str>| {
        let mut event = snapshot(texts);
        let ahead = scrub_ahead(&mut event, Some(home), &|_| None);
        assert!(ahead.is_some());
        register_secrets(arrives.map(str::to_owned));
        send_proof(event, ahead, &|_| None)
    };

    register_secrets([known.to_owned()]);
    let (polled, loads, reads) = send_ahead(&[known], None);
    assert!(polled.is_ready());
    assert_eq!(rx.try_recv().unwrap(), snapshot(&[REDACTED]));
    assert_eq!((loads, reads), (0, 1));

    let (polled, loads, reads) = send_ahead(&[known, later], Some(later));
    assert!(polled.is_ready());
    assert_eq!(rx.try_recv().unwrap(), snapshot(&[REDACTED, REDACTED]));
    assert_eq!((loads, reads), (1, 3));

    let owners = BriefOwners::default();
    send_scrubbed_with_owners(&tx, snapshot(&[known, later]), Some(home), &owners).await;
    assert_eq!(rx.try_recv().unwrap(), snapshot(&[REDACTED, REDACTED]));

    let canary = "CANARYOpaqueInOwnerlessSnapshot";
    let log = SessionLog::new(Box::<MemoryStore>::default(), "s1");
    let mut agent = Agent::new(Fake::new([]), default_session()).with_log(log, log_context());
    let letter = checklist_mail("snapshot-brief", "Task", &[canary]);
    let request = RequestId(2);
    let brief_snapshot = |events| AgentEvent::SessionSnapshot {
        answers: request,
        view: SessionView {
            events,
            ..SessionView::default()
        },
        state: Vec::new(),
        now: now.clone(),
    };
    let ready = checklist_mail("ready-brief", canary, &["Write the tests"]);
    let mut briefs = prime_brief(&mut agent, ready).await;
    briefs.extend(prime_brief(&mut agent, letter).await);
    let ownerless = brief_snapshot(briefs);
    register_secrets([canary.to_owned()]);
    let mut untouched = ownerless.clone();
    assert!(scrub_ahead(&mut untouched, Some(home), &|_| None).is_none());
    assert!(
        untouched == ownerless,
        "a brief revision must leave the original snapshot untouched"
    );
    send_scrubbed_with_owners(&tx, ownerless, Some(home), &owners).await;
    assert!(
        matches!(rx.try_recv(), Ok(AgentEvent::Rejected { request: Some(id), .. }) if id == request),
        "expected a refusal for the ownerless snapshot"
    );
    assert!(rx.try_recv().is_err());

    let late_brief = "CANARYOpaqueRegisteredDuringBriefProjection";
    let letter = checklist_mail("late-brief", "Task", &[late_brief]);
    let brief_only = brief_snapshot(prime_brief(&mut agent, letter).await);
    let owners = agent.brief_owners();
    let resolve = |path: Option<&AgentPath>| owners.resolve(path);
    let expected = held_generation();
    let mut event = brief_only.clone();
    let ahead = scrub_ahead(&mut event, Some(home), &resolve);
    assert!(matches!(ahead, Some(Scrubbed(Some(g))) if g == expected));
    let (polled, loads, reads) = send_proof(event, ahead, &resolve);
    assert!(polled.is_ready());
    assert_eq!((loads, reads), (0, 1));
    assert!(rx.try_recv().unwrap() == brief_only);

    let mut mixed = brief_only;
    let AgentEvent::SessionSnapshot { state, .. } = &mut mixed else {
        unreachable!();
    };
    state.push(AgentEvent::TodosUpdated {
        call_id: None,
        items: vec![item(late_brief, TodoStatus::InProgress)],
    });
    let (ahead, loads, _) = count_held_loads(|| {
        scrub_ahead(&mut mixed, Some(home), &|path| {
            register_secrets([late_brief.to_owned()]);
            resolve(path)
        })
    });
    assert_ne!(held_generation(), expected);
    assert!(
        matches!(ahead, Some(Scrubbed(Some(g))) if g == expected),
        "both stages must prove the generation used by the brief"
    );
    assert_eq!(loads, 1);
    send_scrubbed_from(&tx, mixed, ahead, Some(home), resolve).await;
    match rx.try_recv().unwrap() {
        AgentEvent::SessionSnapshot { view, .. } => assert!(view.events.iter().any(|event| {
            matches!(event, AgentEvent::InputAccepted { text, .. } if text.contains(REDACTED) && !text.contains(late_brief))
        })),
        AgentEvent::Rejected { request: Some(id), .. } => assert_eq!(id, request),
        _ => panic!("expected a redacted or refused snapshot"),
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn scrubbed_link_publish_orders_secret_registration_against_synchronous_enqueue() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;
    use wisp_protocol::link::ToClient;

    use crate::session::{REDACTED, register_secrets, secrets_write_blocked};

    let canary = "CANARYOpaqueRegisteredDuringChecklistPublish";
    let safe = item("Read the plan", TodoStatus::Completed);
    let checklist = |secret| AgentEvent::TodosUpdated {
        call_id: None,
        items: vec![item(secret, TodoStatus::InProgress), safe.clone()],
    };
    let child_audit = |text: &str| {
        ToClient::event(AgentEvent::Agent {
            agent: AgentPath::new("/worker"),
            event: Box::new(AgentEvent::HookApplied {
                hook: "aa/h".into(),
                point: "before-tool".into(),
                turn: None,
                step: None,
                call_id: None,
                input_id: None,
                change: wisp_protocol::HookChange::Input {
                    before: json!({"old": true}),
                    after: json!({"new": text}),
                },
            }),
        })
    };
    let terminal = |text: &str| {
        ToClient::event(AgentEvent::TurnEnded {
            outcome: TurnOutcome::Error {
                kind: ErrorKind::InvalidResponse,
                message: crate::session::compaction_terminal_message(text.to_owned()),
                usage: None,
                cost: None,
                committed_steps: 0,
                detail: None,
                attempts: 1,
                gave_up: None,
                offer: None,
            },
            stats: TurnStats::default(),
        })
    };
    let brief = |prose: &str, step: &str, spanned: bool| {
        let prose = format!("Keep prose {prose}\n- [ ] ");
        let text = format!("{prose}{step}");
        let checklist_spans = if spanned {
            vec![wisp_protocol::TextSpan {
                start: prose.len(),
                end: text.len(),
            }]
        } else {
            Vec::new()
        };
        AgentEvent::InputAccepted {
            opening: false,
            id: wisp_protocol::InputId("mail-brief".into()),
            mode: wisp_protocol::DeliveryMode::Steer,
            text,
            images: Vec::new(),
            replaces: None,
            held: false,
            front: false,
            from: None,
            checklist_spans,
        }
    };
    let cached = [
        ToClient::event(checklist(canary)),
        child_audit(canary),
        terminal(canary),
        ToClient::event(brief(canary, canary, true)),
    ];
    let in_publish = Barrier::new(2);
    let probed = Barrier::new(2);
    let enqueued = AtomicBool::new(false);
    let mut outbound = cached.clone();
    let line = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            in_publish.wait();
            let blocked = secrets_write_blocked();
            probed.wait();
            register_secrets([canary.to_owned()]);
            let ordered = enqueued.load(Ordering::Acquire);
            assert!(blocked, "checklist publish did not hold off a writer");
            assert!(ordered, "registration finished before enqueue");
        });
        let line = with_scrubbed_link_frames(&mut outbound, None, None, |frames| {
            in_publish.wait();
            probed.wait();
            let line = wisp_protocol::jsonl::line(&frames[0]).unwrap();
            enqueued.store(true, Ordering::Release);
            line
        })
        .unwrap();
        worker.join().unwrap();
        line
    });
    assert!(
        line.contains(canary),
        "the first publish preceded registration"
    );
    let mut replay = cached;
    with_scrubbed_link_frames(&mut replay, None, None, |frames| {
        assert_eq!(
            frames,
            &[
                ToClient::event(checklist(REDACTED)),
                child_audit(REDACTED),
                terminal(REDACTED),
                ToClient::event(brief(REDACTED, REDACTED, true)),
            ]
        );
    })
    .unwrap();

    let delta = AgentEvent::TextDelta {
        index: 0,
        text: "still streaming".into(),
    };
    let mut frames = [ToClient::event(delta.clone())];
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            in_publish.wait();
            let blocked = secrets_write_blocked();
            probed.wait();
            assert!(!blocked, "delta publish acquired the registry lock");
        });
        with_scrubbed_link_frames(&mut frames, None, None, |_| {
            in_publish.wait();
            probed.wait();
        })
        .unwrap();
        worker.join().unwrap();
    });

    with_scrubbed_link_frames(
        &mut [ToClient::event(checklist(canary))],
        None,
        None,
        |frames| {
            assert!(secrets_write_blocked());
            assert_eq!(frames, &[ToClient::event(checklist(REDACTED))]);
        },
    )
    .unwrap();
    with_scrubbed_link_frames(
        &mut [ToClient::event(delta.clone())],
        None,
        None,
        |frames| {
            assert!(!secrets_write_blocked());
            assert_eq!(frames, &[ToClient::event(delta)]);
        },
    )
    .unwrap();
    with_scrubbed_link_frames(
        &mut [ToClient::event(brief(canary, canary, true))],
        None,
        None,
        |frames| {
            assert!(secrets_write_blocked());
            assert_eq!(frames, &[ToClient::event(brief(REDACTED, REDACTED, true))]);
        },
    )
    .unwrap();
    with_scrubbed_link_frames(
        &mut [ToClient::event(brief(canary, canary, false))],
        None,
        None,
        |frames| {
            assert!(!secrets_write_blocked());
            assert_eq!(frames, &[ToClient::event(brief(canary, canary, false))]);
        },
    )
    .unwrap();
}
