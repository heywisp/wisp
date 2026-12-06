use std::collections::BTreeMap;

use super::*;
use crate::agent::view::Leaving;
use crate::resume::transcript;

pub(in crate::agent) fn shown(events: &[AgentEvent]) -> Vec<String> {
    let mut out = Vec::new();
    let mut open: BTreeMap<usize, (&str, String)> = BTreeMap::new();
    for event in events {
        match event {
            AgentEvent::TurnStarted { turn, retry_of, .. } => {
                out.push(format!("turn {turn} retry_of {retry_of:?}"));
            }
            AgentEvent::StepStarted { step } => out.push(format!("step {step}")),
            AgentEvent::StepEnded { step, .. } => out.push(format!("step {step} ended")),
            AgentEvent::InputDelivered { ids, step } => {
                out.push(format!("delivered {ids:?} into step {step}"));
            }
            AgentEvent::BlockStarted { index, kind } => {
                let name = match kind {
                    BlockKind::Text => "text",
                    BlockKind::Thinking => "thinking",
                    BlockKind::RedactedThinking => "redacted",
                    _ => continue,
                };
                open.insert(*index, (name, String::new()));
            }
            AgentEvent::TextDelta { index, text } | AgentEvent::ThinkingDelta { index, text } => {
                if let Some((_, body)) = open.get_mut(index) {
                    body.push_str(text);
                }
            }
            AgentEvent::BlockStopped { index } => {
                if let Some((name, body)) = open.remove(index) {
                    out.push(format!("{name}: {body}"));
                }
            }
            AgentEvent::ToolCallRequested { call_id, tool, .. } => {
                out.push(format!("call {call_id} {tool}"));
            }
            AgentEvent::ToolCallFinished {
                call_id,
                outcome,
                output,
                ..
            } => out.push(format!("finished {call_id} {outcome:?} {output:?}")),
            AgentEvent::Citations { index, sources, .. } => {
                let urls: Vec<&str> = sources.iter().map(|s| s.url.as_str()).collect();
                out.push(format!("citations {index} {urls:?}"));
            }
            AgentEvent::TurnEnded { outcome, .. } => out.push(format!("ended {outcome:?}")),
            _ => {}
        }
    }
    out
}

fn accepted_texts(events: &[AgentEvent]) -> BTreeMap<InputId, String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::InputAccepted { id, text, .. } => Some((id.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_replayed_log_shows_what_the_live_turns_showed() {
    let mut h = harness(vec![two_calls(), done("ok"), done("later done")]);
    h.agent = h.agent.with_opening_replay();
    let live = h
        .run(vec![steer("go"), steer("also this"), queue("later")], 2)
        .await;
    let accepted = live.iter().position(|event| {
        matches!(event, AgentEvent::InputAccepted { opening: true, text, .. } if text == "go")
    }).unwrap();
    let started = live
        .iter()
        .position(|event| matches!(event, AgentEvent::TurnStarted { .. }))
        .unwrap();
    assert!(accepted < started);
    assert_eq!(
        crate::session::mirror::log_record(&live[accepted], None),
        None
    );
    assert!(!records(&h.store).iter().any(|record| {
        matches!(&record.event, LogEvent::InputAccepted { text, .. } if text == "go")
    }));
    let replayed = transcript(&records(&h.store), &crate::tool::Toolbox::default(), None);
    assert_eq!(shown(&replayed), shown(&live), "{replayed:#?}");
    let texts = accepted_texts(&replayed);
    for name in ["go", "also this", "later"] {
        assert_eq!(texts.get(&id(name)).map(String::as_str), Some(name));
    }
    let before = records(&h.store);
    let expected = h.agent.view(&before);
    let (events, mut answers) = mpsc::channel(4);
    h.agent.window_left(&events, Leaving::Closed).await;
    let published_spend = h.agent.published_spend;
    h.agent.describe(RequestId(8), false, &events).await;
    assert_eq!(h.agent.published_spend, published_spend);
    let Some(AgentEvent::SessionSnapshot {
        answers: request,
        view,
        now,
        state,
    }) = answers.recv().await
    else {
        panic!("missing session description")
    };
    assert_eq!(request, RequestId(8));
    assert_eq!(view, expected);
    assert_eq!(now, h.agent.now());
    assert!(
        state
            .iter()
            .any(|event| matches!(event, AgentEvent::AgentsSnapshot { request: None, .. }))
    );
    assert_eq!(records(&h.store), before);
    let mut disk = crate::session::JsonlStore::open(h._env.work.join("snapshot")).unwrap();
    for record in &before {
        disk.append("aa", record).unwrap();
    }
    disk.sync("aa").unwrap();
    let seq = before.last().unwrap().seq + 1;
    h.agent = h.agent.with_log(
        SessionLog::continuing(Box::new(disk), "aa", seq),
        log_context(),
    );
    h.agent.describe(RequestId(9), false, &events).await;
    let done = h.agent.queue.done().await;
    h.agent.finish(done, &events).await;
    let Some(AgentEvent::SessionSnapshot {
        view: detached,
        now: detached_now,
        state: detached_state,
        ..
    }) = answers.recv().await
    else {
        panic!("missing detached description")
    };
    assert_eq!(detached, view);
    assert_eq!(detached_now, now);
    assert_eq!(detached_state, state);
}

fn resumed(plan: Vec<Step>, records: &[LogRecord]) -> Harness {
    let env = Env::new("steer-resumed");
    let (tx, rx) = mpsc::channel(128);
    let (staged, provider) = staged(plan);
    provider.send_to(tx.clone());
    let (store, log) = continued(records);
    let agent = Agent::new(staged, default_session())
        .with_clock(TickingClock::new())
        .with_tools(
            ScriptTool::toolbox(tx.clone(), Duration::from_secs(10), Ops::default()),
            env.workspace(),
        )
        .with_platform("Linux")
        .with_resources(None)
        .with_cancel_grace(Duration::from_millis(300))
        .with_log(log, log_context())
        .resume(records, 0)
        .unwrap();
    Harness {
        agent,
        provider,
        tx,
        rx,
        store,
        _env: env,
    }
}

fn accepted_in_order(events: &[AgentEvent]) -> Vec<String> {
    pick!(events, AgentEvent::InputAccepted { text, .. } => text.clone())
}

fn last_user_text(h: &Harness) -> String {
    let requests = h.requests();
    let last = requests.last().unwrap();
    serde_json::to_string(last.last().unwrap()).unwrap()
}

#[tokio::test]
async fn a_log_resumed_twice_replays_every_run_with_its_own_ids() {
    let mut first = harness(vec![done("one")]);
    let mut live = first
        .run(vec![ClientCommand::send("tui-1", "first")], 1)
        .await;
    let mut second = resumed(vec![done("two")], &records(&first.store));
    live.extend(
        second
            .run(vec![ClientCommand::send("tui-1", "second")], 1)
            .await,
    );
    assert!(last_user_text(&second).contains("second"));
    let mut third = resumed(vec![done("three")], &records(&second.store));
    live.extend(
        third
            .run(vec![ClientCommand::send("tui-1", "third")], 1)
            .await,
    );
    assert!(last_user_text(&third).contains("third"));
    let replayed = transcript(
        &records(&third.store),
        &crate::tool::Toolbox::default(),
        None,
    );
    assert_eq!(shown(&replayed), shown(&live), "{replayed:#?}");
    assert_eq!(
        accepted_in_order(&replayed),
        ["first", "second", "third"],
        "{replayed:#?}"
    );
    assert_eq!(
        replayed
            .iter()
            .filter(|e| matches!(e, AgentEvent::SessionResumed { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn a_message_whose_first_reply_was_stopped_is_handed_back_on_resume() {
    for getting_ready in [false, true] {
        let mut h = harness(vec![hanging(&[B::Text("placeholder partial reply")])]);
        h.tx.try_send(steer("started message")).unwrap();
        if getting_ready {
            h.tx.try_send(ClientCommand::GetReady { on: true }).unwrap();
        }
        h.rx.close();
        let stopped = h.drive(Vec::new(), nothing, never, PATIENT).await;
        assert_eq!(
            started(&stopped),
            [1],
            "the message must have opened a turn"
        );
        assert!(withdrawn(&stopped).iter().any(|(ids, by)| {
            ids.contains(&id("started message")) && *by == WithdrawnBy::SessionEnded
        }));
        let logged = test_guard::records(&h.store);
        let back = resumed(vec![done("fresh done")], &logged);
        let returned: Vec<_> = back
            .agent
            .returned_inputs()
            .iter()
            .map(|input| input.text.as_str())
            .collect();
        assert_eq!(
            returned,
            ["started message"],
            "stopped first reply lost its user input; restart={getting_ready}, retry={:?}",
            back.agent.retry_offer()
        );
    }
}

#[tokio::test]
async fn a_message_waiting_when_wisp_stops_comes_back_and_the_next_one_goes_out() {
    let mut h = harness(vec![two_calls(), done("ok"), done("later done")]);
    let live = h
        .run(vec![steer("go"), steer("also this"), queue("later")], 2)
        .await;
    let records = records(&h.store);
    let cut = records
        .iter()
        .rposition(|r| matches!(r.event, LogEvent::TurnStarted { .. }))
        .unwrap();
    let kept = &records[..cut];
    let first_turn = live
        .iter()
        .position(|e| matches!(e, AgentEvent::TurnEnded { .. }))
        .unwrap();
    let mut back = resumed(vec![done("fresh done")], kept);
    let returned: Vec<&str> = back
        .agent
        .returned_inputs()
        .iter()
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(returned, ["later"]);
    let next = back
        .run(vec![ClientCommand::send("tui-9", "fresh")], 1)
        .await;
    assert!(last_user_text(&back).contains("fresh"));
    let replayed = transcript(
        &test_guard::records(&back.store),
        &crate::tool::Toolbox::default(),
        None,
    );
    let mut expected = shown(&live[..=first_turn]);
    expected.extend(shown(&next));
    assert_eq!(shown(&replayed), expected, "{replayed:#?}");
    let texts = accepted_in_order(&replayed);
    assert_eq!(
        texts.last().map(String::as_str),
        Some("fresh"),
        "{texts:#?}"
    );

    let mut lost = Vec::new();
    for getting_ready in [false, true] {
        let returned_ids = ids(&["go", "later"]);
        let mut h = harness(vec![hanging(&[B::Text("partial")])]);
        for command in [steer("go"), queue("later"), ClientCommand::WindowGone] {
            h.tx.try_send(command).unwrap();
        }
        if getting_ready {
            h.tx.try_send(ClientCommand::GetReady { on: true }).unwrap();
        }
        h.rx.close();
        let stopped = h.drive(Vec::new(), nothing, never, PATIENT).await;
        assert!(
            withdrawn(&stopped).iter().any(|(withdrawn, by)| {
                withdrawn.contains(&id("later")) && *by == WithdrawnBy::SessionEnded
            }),
            "{stopped:#?}"
        );
        assert!(!stopped.iter().any(|event| matches!(
            event,
            AgentEvent::InputDelivered { ids, .. } if ids.contains(&id("later"))
        )));
        let logged = test_guard::records(&h.store);
        assert!(
            logged
                .iter()
                .any(|record| matches!(record.event, LogEvent::SessionEnded { .. }))
        );
        let mut back = resumed(vec![done("fresh done")], &logged);
        let returned: Vec<&str> = back
            .agent
            .returned_inputs()
            .iter()
            .map(|input| input.text.as_str())
            .collect();
        if returned != ["go", "later"] {
            lost.push((
                if getting_ready { "restart" } else { "quit" },
                returned.len(),
            ));
            continue;
        }
        assert_eq!(back.agent.returned_inputs()[1].id, id("later"));
        back.run(vec![steer("fresh")], 1).await;
        let logged = test_guard::records(&back.store);
        assert_eq!(
            logged
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    LogEvent::InputWithdrawn { ids, .. } if ids.contains(&id("later"))
                ))
                .count(),
            1
        );
        assert!(logged.iter().any(|r| matches!(
            &r.event, LogEvent::SessionResumed { returned, .. } if returned == &returned_ids
        )));
        let mut again = resumed(Vec::new(), &logged);
        assert_eq!(again.agent.returned_inputs()[1].id, id("later"));
        for take in [false, true] {
            let mut commands = Vec::new();
            if take {
                commands.extend((0..2).map(|_| ClientCommand::ReturnedTaken {
                    ids: returned_ids.clone(),
                }));
            }
            commands.push(ClientCommand::DescribeSession {
                request: RequestId(9),
                tail: false,
            });
            for command in commands {
                again.tx.try_send(command).unwrap();
            }
            again.rx.close();
            let events = again.drive(Vec::new(), nothing, never, PATIENT).await;
            let view = events
                .iter()
                .find_map(|event| match event {
                    AgentEvent::SessionSnapshot { view, .. } => Some(view),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                view.returned
                    .iter()
                    .filter_map(|r| r.id.clone())
                    .collect::<Vec<_>>(),
                if take {
                    Vec::new()
                } else {
                    returned_ids.clone()
                }
            );
            let logged = test_guard::records(&again.store);
            assert_eq!(
                logged
                    .iter()
                    .filter(|r| matches!(
                        &r.event, LogEvent::ReturnedTaken { ids } if ids == &returned_ids
                    ))
                    .count(),
                usize::from(take)
            );
            assert_eq!(
                logged
                    .iter()
                    .filter(|r| matches!(
                        &r.event, LogEvent::InputWithdrawn { ids, .. } if ids.contains(&id("later"))
                    ))
                    .count(),
                1
            );
            again = resumed(Vec::new(), &logged);
            assert_eq!(
                again.agent.returned_inputs().len(),
                if take { 0 } else { returned_ids.len() }
            );
        }
    }
    assert!(
        lost.is_empty(),
        "waiting text lost after shutdown: {lost:?}"
    );
}

#[tokio::test]
async fn describing_a_turn_replays_only_the_cut_and_changes_no_next_request_or_record() {
    let common = Env::new("describe-common");
    let mut requests = Vec::new();
    let mut logged = Vec::new();
    for describe in [false, true] {
        let second = if describe {
            two_calls()
                .then(ClientCommand::WindowGone)
                .then(ClientCommand::DescribeSession {
                    request: RequestId(9),
                    tail: false,
                })
        } else {
            two_calls()
        };
        let mut h = harness(vec![hanging(&[B::Text("partial")]), second, done("done")]);
        h.agent = h.agent.with_tools(
            ScriptTool::toolbox(h.tx.clone(), Duration::from_secs(10), Ops::default()),
            common.workspace(),
        );
        let first = h
            .drive(
                vec![steer("first"), queue("waiting")],
                |event| match event {
                    AgentEvent::TextDelta { text, .. } if text == "partial" => {
                        vec![ClientCommand::Cancel]
                    }
                    _ => Vec::new(),
                },
                turns(1),
                PATIENT,
            )
            .await;
        assert_eq!(terminal(&first), 1);
        let events = h.run(vec![steer("second")], 1).await;
        if describe {
            let (view, state) = events
                .iter()
                .find_map(|event| match event {
                    AgentEvent::SessionSnapshot { view, state, .. } => Some((view, state)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(started(&view.events), [1]);
            assert!(view.input_ids.contains(&id("second").0));
            assert!(view.returned.is_empty());
            assert!(view.events.iter().any(|event| matches!(event,
                AgentEvent::InputAccepted { id: input, held: true, .. } if *input == id("waiting"))));
            assert!(!view.events.iter().any(|event| matches!(event,
                AgentEvent::InputAccepted { id: input, .. } if *input == id("second"))));
            assert!(
                state
                    .iter()
                    .any(|event| matches!(event, AgentEvent::AgentsSnapshot { request: None, .. }))
            );
        }
        logged.push(
            records(&h.store)
                .iter()
                .map(|record| std::mem::discriminant(&record.event))
                .collect::<Vec<_>>(),
        );
        requests.push(h.provider.texts());
    }
    assert_eq!(requests[0], requests[1]);
    assert_eq!(logged[0], logged[1]);
}

#[tokio::test]
async fn a_large_detached_description_does_not_hold_commands_or_turns_and_keeps_its_start_cut() {
    let mut large = done("placeholder");
    for event in &mut large.script {
        if let Ok(ProviderEvent::BlockDelta {
            delta: Delta::Text(text),
            ..
        }) = event
        {
            *text = "placeholder ".repeat(1 << 20);
        }
    }
    let mut h = harness(vec![large, done("next")]);
    h.run(vec![steer("first")], 1).await;
    let (events, mut responses) = mpsc::channel(4);
    h.agent.describe(RequestId(8), false, &events).await;
    let Some(AgentEvent::SessionSnapshot {
        view: expected,
        now,
        state,
        ..
    }) = responses.recv().await
    else {
        panic!("missing on-loop description")
    };
    assert!(expected.events.iter().any(
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text.len() > 8 * 1024 * 1024)
    ));
    let (release, gate) = std::sync::mpsc::channel();
    let mut release = Some(release);
    let seq = h.agent.log.as_ref().unwrap().0.lock().next_seq();
    h.agent = h.agent.with_log(
        SessionLog::continuing(
            Box::new(RecordingStore {
                inner: h.store.clone(),
                ops: Ops::default(),
                read_gate: Some(Arc::new(Mutex::new(Some(gate)))),
            }),
            "s1",
            seq,
        ),
        log_context(),
    );
    let mut answered_command = false;
    let seen = h
        .drive(
            vec![
                ClientCommand::DescribeSession {
                    request: RequestId(9),
                    tail: false,
                },
                ClientCommand::ListAgents {
                    request: RequestId(10),
                },
                steer("second"),
            ],
            |event| {
                if matches!(
                    event,
                    AgentEvent::AgentsSnapshot {
                        request: Some(RequestId(10)),
                        ..
                    }
                ) {
                    answered_command = true;
                }
                if matches!(event, AgentEvent::TurnEnded { .. }) {
                    assert!(answered_command);
                    release.take().unwrap().send(()).unwrap();
                }
                Vec::new()
            },
            |events| {
                events.iter().any(|event| {
                    matches!(
                        event,
                        AgentEvent::SessionSnapshot {
                            answers: RequestId(9),
                            ..
                        }
                    )
                })
            },
            PATIENT,
        )
        .await;
    let (view, captured_now, captured_state) = seen
        .iter()
        .find_map(|event| match event {
            AgentEvent::SessionSnapshot {
                view, now, state, ..
            } => Some((view, now, state)),
            _ => None,
        })
        .unwrap();
    assert!(view == &expected, "detached and on-loop views differ");
    assert_eq!(captured_now, &now);
    assert_eq!(captured_state, &state);
    assert_eq!(started(&view.events), [1]);
    assert_eq!(started(&seen), [2]);
}

#[tokio::test]
async fn session_snapshot_applies_post_cut_brief_revisions_to_history_and_waiting_mail() {
    use crate::agent::testing::{brief_announcements, checklist_mail, prime_brief};
    use crate::session::SessionStore;

    for disk_backed in [false, true] {
        let canary = format!("CANARYOpaqueAtViewCut-{disk_backed}");
        let mut h = harness(Vec::new());
        prime_brief(
            &mut h.agent,
            checklist_mail("cut", "Task at cut", &[&canary]),
        )
        .await;
        let opening = h.agent.inbox.waiting_mail_cloned(0).unwrap();
        let (events, mut received) = mpsc::channel(16);
        let row = serde_json::from_value(
            json!({"type":"turn_started","turn":1,"inputs":[opening.logged()]}),
        )
        .unwrap();
        h.agent.log(&events, row).await;
        h.agent.cut_view();
        let before = records(&h.store);
        if disk_backed {
            let mut disk =
                crate::session::JsonlStore::open(h._env.work.join("cut-snapshot")).unwrap();
            for row in &before {
                disk.append("aa", row).unwrap();
            }
            h.agent = h.agent.with_log(
                SessionLog::continuing(Box::new(disk), "aa", before.last().unwrap().seq + 1),
                log_context(),
            );
        }
        crate::session::register_secrets([canary.clone()]);
        brief_announcements(&mut h.agent).await;
        h.agent.brief_owner.lock().waiting.remove(&opening.id);
        crate::session::reset_held_for_test();
        assert!(crate::session::held().is_empty());
        h.agent.describe(RequestId(8), false, &events).await;
        if disk_backed {
            let done = h.agent.queue.done().await;
            h.agent.finish(done, &events).await;
        }
        let AgentEvent::SessionSnapshot { view, .. } = received.recv().await.unwrap() else {
            panic!("missing snapshot");
        };
        let texts: Vec<_> = pick!(&view.events, AgentEvent::InputAccepted { id, text, .. } => (id.as_str(), text.as_str())).into_iter().filter_map(|(id,text)| (id == "mail-cut").then_some(text)).collect();
        assert_eq!(texts.len(), 2, "{:?}", view.events);
        assert!(
            texts
                .iter()
                .all(|text| text.contains("[redacted]") && !text.contains(&canary))
        );
    }
}

#[tokio::test]
async fn a_blocked_snapshot_is_published_only_after_its_first_brief_revision_is_durable() {
    use crate::agent::testing::{
        BriefFailStore, assert_resumed_brief, checklist_mail, prime_brief,
    };

    for point in ["persist", "append"] {
        let canary = format!("CANARYOpaqueAtSnapshotCapacity-{point}");
        let task = "Keep the snapshot task prose";
        let mut h = harness(Vec::new());
        h.agent = h.agent.with_log(
            SessionLog::new(Box::new(BriefFailStore::new(h.store.clone(), point)), "s1"),
            log_context(),
        );
        prime_brief(&mut h.agent, checklist_mail("snapshot", task, &[&canary])).await;
        h.agent.cut_view();
        let before = records(&h.store);
        let (events, mut received) = mpsc::channel(1);
        events
            .try_send(AgentEvent::LogDisabled {
                reason: "test capacity".into(),
            })
            .unwrap();
        let mut snapshot = std::pin::pin!(h.agent.describe(RequestId(48), false, &events));
        assert!(futures::poll!(snapshot.as_mut()).is_pending());
        assert_eq!(records(&h.store), before);
        crate::session::register_secrets([canary.clone()]);
        assert!(matches!(
            received.try_recv(),
            Ok(AgentEvent::LogDisabled { .. })
        ));
        if point == "persist" {
            snapshot.await;
            let rows = records(&h.store);
            assert_eq!(rows.len(), before.len() + 1);
            assert!(
                matches!(&rows.last().unwrap().event, LogEvent::InputRevised { turn: None, inputs } if inputs.len() == 1 && inputs[0].text.contains("[redacted]") && !inputs[0].text.contains(&canary))
            );
            let AgentEvent::SessionSnapshot {
                answers: RequestId(48),
                view,
                ..
            } = received.try_recv().unwrap()
            else {
                panic!("snapshot was not the first observer");
            };
            assert!(view.events.iter().any(|event| matches!(event, AgentEvent::InputAccepted { text, .. } if text.contains(task) && text.contains("[redacted]") && !text.contains(&canary))));
            assert_resumed_brief(&rows, task, &canary).await;
        } else {
            let disabled = tokio::select! {
                biased;
                () = snapshot.as_mut() => panic!("the refusal did not wait for capacity"),
                event = received.recv() => event,
            };
            assert!(matches!(disabled, Some(AgentEvent::LogDisabled { .. })));
            snapshot.await;
            assert_eq!(records(&h.store), before);
            assert!(matches!(
                received.try_recv(),
                Ok(AgentEvent::Rejected {
                    request: Some(RequestId(48)),
                    ..
                })
            ));
        }
        assert!(received.try_recv().is_err());
    }
}

#[cfg(unix)]
mod tail_marks {
    use super::*;
    use crate::agent::testing::{brief_announcements, checklist_mail, prime_brief};
    use crate::session::{JsonlStore, ResumeLock, Tail, TailNow};
    use std::path::Path;

    const SESSION: &str = "aa";

    fn disk(path: &Path, turns: usize, resume: bool) -> Harness {
        disk_with(path, vec![done("CANARY finished"); turns], resume)
    }

    fn disk_with(path: &Path, steps: Vec<Step>, resume: bool) -> Harness {
        let mut h = harness(steps);
        let mut store = JsonlStore::open(path).unwrap();
        let log = if resume {
            let reopened = store.reopen(SESSION, ResumeLock::Required).unwrap();
            let log = SessionLog::continuing(Box::new(store), SESSION, reopened.next_seq);
            h.agent = h
                .agent
                .with_log(log, log_context())
                .resume_lines(reopened.lines, reopened.truncated_bytes)
                .unwrap();
            return h;
        } else {
            SessionLog::new(Box::new(store), SESSION)
        };
        h.agent = h.agent.with_log(log, log_context());
        h
    }

    async fn fill(h: &mut Harness, numbers: impl IntoIterator<Item = usize>) {
        for n in numbers {
            h.run(
                vec![ClientCommand::send(format!("tui-{n}"), "CANARY filler")],
                1,
            )
            .await;
        }
    }

    fn log(h: &Harness) -> std::sync::MutexGuard<'_, SessionLog> {
        h.agent.log.as_ref().unwrap().0.lock()
    }

    fn tail_of(h: &Harness, cut: u64) -> (Tail, Vec<LogRecord>) {
        let log = log(h);
        let tail = log.tail(cut, &TailNow::default()).unwrap();
        let lookups = log
            .store()
            .ranges(SESSION, &tail.ranges[..tail.ranges.len() - 1])
            .unwrap()()
        .unwrap();
        (tail, lookups)
    }

    async fn describe(h: &mut Harness, tail: bool, after_capture: impl FnOnce()) -> AgentEvent {
        let (events, mut received) = mpsc::channel(32);
        h.agent.describe(RequestId(8), tail, &events).await;
        after_capture();
        let done = h.agent.queue.done().await;
        h.agent.finish(done, &events).await;
        received.recv().await.unwrap()
    }

    async fn view(h: &mut Harness, tail: bool) -> wisp_protocol::SessionView {
        let AgentEvent::SessionSnapshot { view, .. } = describe(h, tail, || {}).await else {
            panic!("missing snapshot")
        };
        view
    }

    #[tokio::test]
    async fn external_chats_keep_the_full_view_and_their_rewind_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 11, false);
        fill(&mut h, 1..=11).await;
        h.agent.connections[h.agent.endpoint].provider = h.provider.view(|knobs| {
            knobs.external = Some(crate::test_guard::external_launch(dir.path()));
        });
        assert!(h.agent.external());
        assert_eq!(tail_of(&h, h.agent.view_cut.seq.unwrap()).0.before, 1);
        let full = view(&mut h, false).await;
        let asked = view(&mut h, true).await;
        assert_eq!(asked, full);
        assert_eq!(asked.earlier, None);
        let request = RequestId(22);
        let events = h
            .idle(vec![ClientCommand::Rewind {
                to: wisp_protocol::RewindPoint::Turn { turn: 1 },
                request,
            }])
            .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Rejected {
            request: Some(answer), kind: Some(RejectKind::NotRewindable), reason, ..
        } if *answer == request && reason == crate::agent::EXTERNAL_REWIND))
        );
    }

    fn recorded_setting(endpoint: &str, model: &str) -> LogEvent {
        serde_json::from_value(json!({
            "type": "settings_changed", "endpoint_name": endpoint,
            "model": model, "effort": "medium", "cache": {"type":"kept"},
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_tail_pair_is_scrubbed_after_capture_and_when_opened_is_published() {
        use wisp_protocol::link::{ToClient, read};
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 12, false);
        fill(&mut h, [1]).await;
        let model = "CANARY-long-boundary-model-name";
        let endpoint = "BoundaryQ6";
        assert!(log(&h).record(recorded_setting(endpoint, model)).is_none());
        fill(&mut h, 2..=12).await;
        let before = view(&mut h, true).await.started.unwrap();
        assert_eq!((&*before.model, &*before.endpoint), (model, endpoint));
        crate::session::register_secrets([model.to_owned()]);
        let (events, mut received) = mpsc::channel(32);
        h.agent.describe(RequestId(8), true, &events).await;
        let done = h.agent.queue.done().await;
        crate::session::register_secrets([endpoint.to_owned()]);
        h.agent.finish(done, &events).await;
        let event = received.recv().await.unwrap();
        let encoded = wisp_protocol::jsonl::line(&ToClient::event(event.clone())).unwrap();
        assert!(!encoded.contains(model) && !encoded.contains(endpoint));
        assert!(
            matches!(read::<ToClient>(&encoded), Some(ToClient::Event(event))
            if matches!(&*event, AgentEvent::SessionSnapshot { view, .. } if view.started.as_ref().is_some_and(|pair| pair.model == crate::session::REDACTED)))
        );
        let AgentEvent::SessionSnapshot {
            mut view, mut now, ..
        } = event
        else {
            panic!("missing snapshot")
        };
        assert_eq!(view.earlier, Some(2));
        let pair = view.started.as_mut().unwrap();
        assert_eq!(pair.model, crate::session::REDACTED);
        assert_eq!(pair.endpoint, crate::session::REDACTED);
        let last = "CANARY-late-open-model";
        pair.model = last.into();
        view.retried_on.insert(3, pair.clone());
        let short = "TailQ8";
        now.model = format!("nightly{short}build");
        let fixtures = crate::test_guard::protocol_fixtures();
        let load = |name| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(fixtures.join(name)).unwrap()).unwrap()
        };
        let mut finished = load("event_tool_call_finished_result.json");
        finished["result"] = serde_json::json!(format!("account nightly{short}build"));
        let mut notice = load("event_input_accepted_mail.json");
        notice["from"]["kind"] = serde_json::json!("notice");
        notice["text"] = finished["result"].clone();
        for row in [finished, notice] {
            view.events.push(serde_json::from_value(row).unwrap());
        }
        let captured = view.clone();
        let mut opening: Box<wisp_protocol::Opening> = Box::new(
            serde_json::from_str(include_str!(
                "../../../../../wisp-protocol/tests/fixtures/opening.json"
            ))
            .unwrap(),
        );
        opening.model = now.model.clone();
        let mut frames = [ToClient::Opened {
            opening,
            view,
            now: Some(now),
        }];
        crate::session::register_secrets([last.to_owned(), short.into()]);
        crate::agent::with_scrubbed_link_frames(&mut frames, None, None, |frames| {
            let encoded = wisp_protocol::jsonl::line(&frames[0]).unwrap();
            assert!(!encoded.contains("CANARY-") && !encoded.contains(short));
            assert!(encoded.matches("nightly[redacted]build").count() >= 4);
            assert!(
                matches!(read::<ToClient>(&encoded), Some(ToClient::Opened { view, .. })
                if view.retried_on[&3].model == crate::session::REDACTED)
            );
        })
        .unwrap();
        assert!(serde_json::to_string(&captured).unwrap().contains(short));
    }

    #[tokio::test]
    async fn opaque_delivery_and_returned_ids_survive_full_and_tail_publication() {
        use wisp_protocol::link::{ToClient, read};
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 11, false);
        fill(&mut h, 1..=10).await;
        let key = "user-CANARY0123456789ABCDEFGHJK";
        h.run(vec![ClientCommand::send(key, "CANARY delivered")], 1)
            .await;
        let saved = "CANARY-opaque-draft-saved";
        let late = "CANARY-opaque-draft-after-view";
        let opening: Box<wisp_protocol::Opening> = serde_json::from_str(include_str!(
            "../../../../../wisp-protocol/tests/fixtures/opening.json"
        ))
        .unwrap();
        h.agent.returned.push(crate::agent::repair::ReturnedInput {
            id: id(key),
            text: format!("draft {saved} and {late}"),
            images: Vec::new(),
            missing: Vec::new(),
        });
        crate::session::register_secrets([saved.to_owned()]);
        let mut frames = Vec::new();
        for tail in [false, true] {
            let snapshot = describe(&mut h, tail, || {}).await;
            let encoded = wisp_protocol::jsonl::line(&ToClient::event(snapshot)).unwrap();
            assert!(!encoded.contains(saved));
            let Some(ToClient::Event(event)) = read::<ToClient>(&encoded) else {
                panic!("snapshot frame did not decode")
            };
            let AgentEvent::SessionSnapshot { view, now, .. } = *event else {
                panic!("not a snapshot")
            };
            assert_eq!(view.earlier, tail.then_some(1));
            assert!(view.input_ids.iter().any(|id| id == key));
            assert!(view.events.iter().any(|event| matches!(event, AgentEvent::InputDelivered { ids, .. } if ids.contains(&id(key)))));
            assert_eq!(view.returned[0].id, Some(id(key)));
            assert!(view.returned[0].text.contains(late));
            frames.push(ToClient::Opened {
                opening: opening.clone(),
                view,
                now: Some(now),
            });
        }
        let ToClient::Opened { view, .. } = &frames[0] else {
            unreachable!()
        };
        frames.push(ToClient::Opened {
            opening,
            now: None,
            view: wisp_protocol::SessionView {
                returned: view.returned.clone(),
                ..Default::default()
            },
        });
        crate::session::register_secrets([late.to_owned()]);
        crate::agent::with_scrubbed_link_frames(&mut frames, None, None, |frames| {
            for frame in frames {
                let encoded = wisp_protocol::jsonl::line(frame).unwrap();
                assert!(!encoded.contains(saved) && !encoded.contains(late));
                let Some(ToClient::Opened { view, .. }) = read::<ToClient>(&encoded) else {
                    panic!("opened frame did not decode")
                };
                assert_eq!(view.returned[0].id, Some(id(key)));
                assert!(view.events.is_empty() || view.input_ids.iter().any(|id| id == key));
            }
        })
        .unwrap();
    }

    #[tokio::test]
    async fn omitted_consumed_inputs_do_not_change_live_tail_ids_or_bytes() {
        let mut opened = Vec::new();
        for count in [1, 24] {
            let dir = tempfile::tempdir().unwrap();
            let mut h = disk(dir.path(), 12, false);
            let mut inputs = vec![ClientCommand::send("tui-500", "CANARY opening")];
            inputs.extend(
                (1..=count)
                    .map(|n| ClientCommand::queue(format!("CANARY-consumed-{n}"), "omitted")),
            );
            h.run(inputs, 2).await;
            fill(&mut h, 3..=12).await;
            h.agent.inbox.route(&id("tui-600"));
            let full = view(&mut h, false).await;
            let tail = view(&mut h, true).await;
            assert_eq!(tail.earlier, Some(2));
            assert_eq!(
                full.input_ids
                    .iter()
                    .filter(|id| id.starts_with("CANARY-consumed"))
                    .collect::<BTreeSet<_>>()
                    .len(),
                count
            );
            assert!(
                !tail
                    .input_ids
                    .iter()
                    .any(|id| id.starts_with("CANARY-consumed") || id == "tui-500")
            );
            assert!(tail.input_ids.iter().any(|id| id == "tui-600"));
            let mut tail = tail;
            for event in &mut tail.events {
                if let AgentEvent::TurnEnded { stats, .. } = event {
                    stats.duration_ms = 0;
                    stats.first_byte_ms = stats.first_byte_ms.map(|_| 0);
                } else if let AgentEvent::HookRan { ms, .. } = event {
                    *ms = 0;
                }
            }
            opened.push((
                wisp_protocol::jsonl::line(&tail).unwrap().len(),
                tail.input_ids,
            ));
        }
        assert_eq!(opened[0], opened[1]);
    }

    #[tokio::test]
    async fn a_legacy_opening_pair_uses_the_full_views_endpoint_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 1, false);
        fill(&mut h, [1]).await;
        let mut opening = log(&h)
            .store()
            .read(SESSION)
            .unwrap()
            .into_iter()
            .find_map(|row| {
                matches!(&row.event, LogEvent::SessionStarted { .. }).then_some(row.event)
            })
            .unwrap();
        let LogEvent::SessionStarted {
            endpoint_name,
            model,
            ..
        } = &mut opening
        else {
            unreachable!()
        };
        *endpoint_name = None;
        let model = model.clone();
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 11, false);
        assert!(log(&h).record(opening).is_none());
        h.agent.log_started = true;
        fill(&mut h, [1]).await;
        let endpoint = h.agent.endpoint_name().to_owned();
        assert!(
            log(&h)
                .record(recorded_setting(&endpoint, &model))
                .is_none()
        );
        fill(&mut h, 2..=11).await;
        assert_eq!(tail_of(&h, h.agent.view_cut.seq.unwrap()).0.before, 1);
        let full = view(&mut h, false).await;
        let fallback = view(&mut h, true).await;
        assert_eq!(fallback, full);
        assert_eq!(fallback.started.unwrap().endpoint, endpoint);
    }

    #[tokio::test]
    async fn tail_replays_a_crossing_queue_and_letter_once() {
        let dir = tempfile::tempdir().unwrap();
        let done = done("CANARY finished");
        let failed = Step::from(vec![
            Ok(ProviderEvent::Sending),
            Err(ProviderError::new(ErrorKind::Overloaded, "CANARY retry")),
        ]);
        let mut steps = vec![done.clone(), blank(), done.clone(), failed];
        steps.extend(vec![done; 8]);
        let mut h = disk_with(dir.path(), steps, false);
        prime_brief(
            &mut h.agent,
            checklist_mail("old", "CANARY omitted letter", &["old"]),
        )
        .await;
        fill(&mut h, [1]).await;
        prime_brief(
            &mut h.agent,
            checklist_mail("crossing", "CANARY crossing letter", &["new"]),
        )
        .await;
        h.run(
            vec![
                ClientCommand::send("tui-2", "CANARY boundary"),
                ClientCommand::queue("tui-3", "CANARY queued"),
            ],
            2,
        )
        .await;
        fill(&mut h, [4]).await;
        h.run(
            vec![ClientCommand::Retry {
                turn: 4,
                endpoint: None,
                request: RequestId(20),
            }],
            1,
        )
        .await;
        fill(&mut h, 6..=12).await;
        let full = view(&mut h, false).await;
        let tail = view(&mut h, true).await;
        assert_eq!(tail.earlier, Some(2));
        let suffix = |v: &wisp_protocol::SessionView| {
            let at = v
                .events
                .iter()
                .position(|event| matches!(event, AgentEvent::TurnStarted { turn: 3, .. }))
                .unwrap();
            v.events[at..]
                .iter()
                .filter(|event| !matches!(event, AgentEvent::TodosUpdated { call_id: None, .. }))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(suffix(&tail), suffix(&full));
        assert_eq!(tail.retried_on, full.retried_on);
        assert!(tail.retried_on.contains_key(&5));
        let letters =
            pick!(&tail.events, AgentEvent::InputAccepted { id, from: Some(_), .. } => id.as_str());
        assert_eq!(letters, ["mail-crossing"]);
        assert_eq!(accepted_texts(&tail.events)[&id("tui-3")], "CANARY queued");
        assert!(
            tail.events
                .iter()
                .any(|event| matches!(event, AgentEvent::TodosUpdated { call_id: None, .. }))
        );
    }

    #[tokio::test]
    async fn a_resumed_tail_uses_durable_mail_revisions_for_waiting_and_delivered_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 11, false);
        fill(&mut h, 1..=11).await;
        drop(h);
        let mut h = disk(dir.path(), 1, true);
        let (events, _received) = mpsc::channel(32);
        h.agent.start_log(&events).await;
        let canary = "CANARYLateTailBriefValue";
        let note = crate::agent::mail::Mail {
            text: "CANARY ordinary letter".into(),
            checklist_spans: Vec::new(),
            ..checklist_mail("ordinary", "", &[])
        };
        prime_brief(&mut h.agent, note).await;
        prime_brief(
            &mut h.agent,
            checklist_mail("brief", "CANARY task", &[canary]),
        )
        .await;
        h.agent.cut_view();
        crate::session::register_secrets([canary.to_owned()]);
        brief_announcements(&mut h.agent).await;
        h.agent.brief_owner.lock().waiting.remove(&id("mail-brief"));
        crate::session::reset_held_for_test();
        assert!(log(&h).store().read(SESSION).unwrap().iter().any(|row| {
            row.seq >= h.agent.view_cut.seq.unwrap()
                && matches!(&row.event, LogEvent::InputRevised { inputs, .. } if inputs.iter().any(|input| input.id == id("mail-brief")))
        }));
        for delivered in [false, true] {
            if delivered {
                fill(&mut h, [12]).await;
            }
            let full = view(&mut h, false).await;
            let tail = view(&mut h, true).await;
            assert!(tail.earlier.is_some());
            let mail = |v: &wisp_protocol::SessionView| pick!(&v.events, AgentEvent::InputAccepted { id, text, from: Some(from), .. } => (id.clone(), text.clone(), from.clone()));
            let got = mail(&tail);
            assert_eq!(got, mail(&full));
            assert_eq!(got.len(), 2);
            assert!(got.iter().all(|(id, _, _)| tail.input_ids.contains(&id.0)));
            assert!(got.iter().any(|(id, text, _)| id.as_str() == "mail-brief" && text.contains("[redacted]")));
            assert!(!serde_json::to_string(&tail).unwrap().contains(canary));
        }
    }

    #[tokio::test]
    async fn a_tail_keeps_restored_mail_masked_after_two_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let canary = "CANARYOpaqueAfterTwoReopens";
        let mut first = disk_with(dir.path(), vec![blank()], false);
        prime_brief(
            &mut first.agent,
            checklist_mail("restored", "Example task", &[canary]),
        )
        .await;
        fill(&mut first, [1]).await;
        drop(first);

        let mut steps = vec![blank()];
        steps.extend(vec![done("CANARY finished"); 9]);
        let mut live = disk_with(dir.path(), steps, true);
        fill(&mut live, [2]).await;
        crate::session::register_secrets([canary.to_owned()]);
        brief_announcements(&mut live.agent).await;
        fill(&mut live, 3..=11).await;
        drop(live);
        crate::session::reset_held_for_test();
        assert!(crate::session::held().is_empty());

        let mut resumed = disk(dir.path(), 0, true);
        let (events, _received) = mpsc::channel(32);
        resumed.agent.start_log(&events).await;
        let full = view(&mut resumed, false).await;
        let tail = view(&mut resumed, true).await;
        assert_eq!(full.earlier, None);
        assert_eq!(tail.earlier, Some(1));
        let letter = id("mail-restored");
        let masked = &accepted_texts(&full.events)[&letter];
        assert!(masked.contains("Example task\n\nChecklist:\n- [ ] [redacted]"));
        assert!(!masked.contains(canary));
        assert_eq!(&accepted_texts(&tail.events)[&letter], masked);
        assert!(!serde_json::to_string(&full).unwrap().contains(canary));
        assert!(!serde_json::to_string(&tail).unwrap().contains(canary));
    }

    #[tokio::test]
    async fn a_tail_keeps_the_logged_next_window_number_across_reopen() {
        use wisp_protocol::WINDOW_INPUT_ID_PREFIX;
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 111, false);
        fill(&mut h, [567]).await;
        for n in 1..=110 {
            h.run(
                vec![ClientCommand::send(
                    format!("family-{n}-1"),
                    "CANARY family",
                )],
                1,
            )
            .await;
        }
        for resumed in [false, true] {
            if resumed {
                drop(h);
                h = disk(dir.path(), 0, true);
                let (events, _) = mpsc::channel(32);
                h.agent.start_log(&events).await;
            }
            let full = view(&mut h, false).await;
            let tail = view(&mut h, true).await;
            assert!(tail.earlier.is_some());
            let logged = crate::agent::view::input_ids(&log(&h).store().read(SESSION).unwrap());
            assert!(tail.input_ids.iter().all(|id| logged.contains(id)));
            for view in [full, tail] {
                let last = InputId::highest_numbered(
                    WINDOW_INPUT_ID_PREFIX,
                    view.input_ids.iter().map(String::as_str),
                );
                assert_eq!(last + 1, 568);
            }
        }
    }

    #[tokio::test]
    async fn a_failed_range_returns_the_full_description_or_its_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 11, false);
        fill(&mut h, 1..=11).await;
        assert_eq!(view(&mut h, true).await.earlier, Some(1));
        let full = view(&mut h, false).await;
        let path = log(&h).location().unwrap();
        let old = dir.path().join("old");
        let replacement = dir.path().join("replacement");
        std::fs::copy(&path, &replacement).unwrap();
        let replaced = describe(&mut h, true, || {
            std::fs::rename(&path, &old).unwrap();
            std::fs::rename(&replacement, &path).unwrap();
        })
        .await;
        assert!(matches!(replaced, AgentEvent::SessionSnapshot { view, .. } if view == full));
        std::fs::rename(&old, &path).unwrap();
        let absent = describe(&mut h, true, || std::fs::remove_file(&path).unwrap()).await;
        assert!(
            matches!(absent, AgentEvent::Rejected { request: Some(RequestId(8)), reason, .. } if reason == crate::agent::view::UNREAD)
        );
    }

    #[tokio::test]
    async fn describing_a_tail_makes_no_request_and_writes_no_bytes() {
        let mut next = Vec::new();
        for describe in [None, Some(false), Some(true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut h = disk(dir.path(), 12, false);
            fill(&mut h, 1..=11).await;
            let path = log(&h).location().unwrap();
            let before = std::fs::read(&path).unwrap();
            if let Some(tail) = describe {
                assert_eq!(view(&mut h, tail).await.earlier, tail.then_some(1));
            }
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(h.requests().len(), 11);
            fill(&mut h, [12]).await;
            next.push(h.requests().pop().unwrap());
        }
        assert_eq!(next[0], next[1]);
        assert_eq!(next[0], next[2]);
    }

    #[tokio::test]
    async fn hosted_start_after_a_crash_repairs_the_open_turn_before_taking_the_cut() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = disk(dir.path(), 12, false);
        fill(&mut h, 1..=12).await;
        let mut opening = log(&h)
            .store()
            .read(SESSION)
            .unwrap()
            .into_iter()
            .find_map(|row| match row.event {
                event @ LogEvent::TurnStarted { turn: 12, .. } => Some(event),
                _ => None,
            })
            .unwrap();
        if let LogEvent::TurnStarted {
            turn,
            input_id,
            inputs,
            ..
        } = &mut opening
        {
            *turn = 13;
            *input_id = Some(id("tui-13"));
            for input in inputs {
                input.id = id("tui-13");
            }
        }
        assert!(log(&h).record(opening).is_none());
        drop(h);
        let mut h = disk(dir.path(), 0, true);
        assert!(h.agent.view_cut.seq.is_none());
        assert_eq!(view(&mut h, true).await.earlier, None);
        let (events, _received) = mpsc::channel(64);
        h.agent.start_log(&events).await;
        assert_eq!(h.agent.view_cut.seq, Some(log(&h).next_seq()));
        let full = view(&mut h, false).await;
        let tail = view(&mut h, true).await;
        let earlier = tail.earlier.unwrap();
        assert_eq!(started(&full.events), (1..=13).collect::<Vec<_>>());
        assert_eq!(
            started(&tail.events),
            (earlier + 1..=13).collect::<Vec<_>>()
        );
        assert_eq!(terminal(&tail.events), 13 - earlier as usize);
    }

    #[tokio::test]
    async fn seeded_tail_keeps_crossing_inputs_not_old_uses_and_tracks_restored_mail() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = disk(dir.path(), 1, false);
        prime_brief(
            &mut first.agent,
            checklist_mail("old", "CANARY old letter", &["finished"]),
        )
        .await;
        first
            .run(vec![ClientCommand::send("tui-1", "CANARY old use")], 1)
            .await;
        drop(first);

        let mut live = disk(dir.path(), 11, true);
        live.run(
            vec![
                ClientCommand::send("tui-2", "CANARY ahead"),
                ClientCommand::queue("tui-1", "CANARY crossing"),
            ],
            2,
        )
        .await;
        fill(&mut live, 3..=11).await;
        let cut = live.agent.view_cut.seq.unwrap();
        let pending = id("mail-pending");
        let late = "CANARYOpaqueAtTailResume";
        prime_brief(
            &mut live.agent,
            checklist_mail("pending", "CANARY waiting", &[late]),
        )
        .await;
        crate::session::register_secrets([late.to_owned()]);
        brief_announcements(&mut live.agent).await;
        let (live_tail, live_lookups) = tail_of(&live, cut);
        let expected = {
            let log = log(&live);
            let (accept, latest) = log.input_rows_for_test(&pending).unwrap();
            assert!(accept < latest);
            (accept, latest)
        };
        drop(live);

        let resumed = disk(dir.path(), 0, true);
        let (seeded_tail, seeded_lookups) = tail_of(&resumed, cut);
        assert_eq!(seeded_tail, live_tail);
        assert!(
            seeded_lookups
                .iter()
                .all(|record| live_lookups.contains(record))
        );
        let crossing = pick!(&seeded_lookups, LogRecord { event: LogEvent::InputAccepted { text, .. }, .. } => text.as_str());
        assert_eq!(crossing, ["CANARY crossing"]);
        assert_eq!(log(&resumed).input_rows_for_test(&pending), Some(expected));
    }

    #[tokio::test]
    async fn requeued_mail_crosses_an_eligible_end_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut steps = vec![blank()];
        steps.extend(vec![done("CANARY committed"); 10]);
        let mut live = disk_with(dir.path(), steps, false);
        prime_brief(
            &mut live.agent,
            checklist_mail("retry", "CANARY requeue", &["wait"]),
        )
        .await;
        let events = live
            .run(vec![ClientCommand::send("tui-1", "CANARY blank")], 1)
            .await;
        assert!(matches!(
            outcomes(&events)[..],
            [TurnOutcome::Completed {
                committed: false,
                ..
            }]
        ));
        fill(&mut live, 2..=11).await;
        let cut = live.agent.view_cut.seq.unwrap();
        let before = tail_of(&live, cut);
        assert_eq!(before.0.before, 1);
        assert_eq!(
            pick!(&before.1, LogRecord { event: LogEvent::InputAccepted { id, from: Some(_), .. }, .. } => id.as_str()),
            ["mail-retry"]
        );
        assert!(
            before
                .1
                .iter()
                .any(|row| matches!(row.event, LogEvent::TurnStarted { turn: 1, .. }))
        );
        drop(live);
        let resumed = disk(dir.path(), 0, true);
        assert_eq!(tail_of(&resumed, cut), before);
    }

    async fn with_rewrite(mut h: Harness) -> Harness {
        use crate::agent::tests::with_sections;
        use wisp_plugin_api::hooks::{Event, Reply};
        use wisp_plugin_testkit::hooks;

        let manifest = hooks::manifest(
            "aa",
            "\n[[hooks]]\nname = \"rewrite\"\npoint = \"user-input\"\n",
        );
        let make = hooks::instantiate(
            Arc::new(|_, _, event| {
                let Event::UserInput(input) = event else {
                    unreachable!()
                };
                Box::pin(async move { Reply::Rewrite(format!("{} changed", input.text)) })
            }),
            hooks::Calls::default(),
        );
        h.agent = with_sections(h.agent, vec![(manifest, make)]).await;
        h
    }

    async fn interrupt_after_rewrite(mut h: Harness, id: &str) -> u64 {
        let (events, _rx) = mpsc::channel(128);
        let (_tx, mut commands) = mpsc::channel(4);
        let inputs = h
            .agent
            .idle_command(ClientCommand::send(id, "CANARY orphan"), &events)
            .await
            .unwrap();
        assert!(
            h.agent
                .take_inputs(inputs, None, &mut commands, &events)
                .await
                .is_some()
        );
        let rows = log(&h).store().read(SESSION).unwrap();
        let row = rows.last().unwrap();
        assert!(
            matches!(&row.event, LogEvent::HookApplied { input_id: Some(written), .. } if written.as_str() == id)
        );
        row.seq
    }

    fn rewrite_lookups(h: &Harness) -> Vec<u64> {
        let (_, rows) = tail_of(h, h.agent.view_cut.seq.unwrap());
        pick!(rows, LogRecord { seq, event: LogEvent::HookApplied { .. }, .. } => seq)
    }

    #[tokio::test]
    async fn a_pre_turn_rewrite_survives_an_interrupted_run_until_the_reused_id_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = with_rewrite(disk(dir.path(), 1, false)).await;
        fill(&mut first, [1]).await;
        let seq = interrupt_after_rewrite(first, "tui-2").await;
        let mut resumed = disk(dir.path(), 22, true);
        fill(&mut resumed, 3..=13).await;
        resumed
            .run(
                vec![ClientCommand::send("tui-2", "CANARY orphan changed")],
                1,
            )
            .await;
        assert_eq!(rewrite_lookups(&resumed), [seq]);
        let tail = view(&mut resumed, true).await;
        assert!(tail.earlier.is_some());
        assert_eq!(
            pick!(&tail.events, AgentEvent::HookApplied { input_id: Some(id), .. } => id.as_str()),
            ["tui-2"]
        );
        fill(&mut resumed, 14..=23).await;
        assert!(rewrite_lookups(&resumed).is_empty());
    }

    #[tokio::test]
    async fn more_interrupted_runs_do_not_add_unused_rewrites_to_a_fixed_suffix() {
        let mut lookup_counts = Vec::new();
        for runs in [1, 20] {
            let dir = tempfile::tempdir().unwrap();
            for n in 0..runs {
                let h = with_rewrite(disk(dir.path(), 0, n != 0)).await;
                interrupt_after_rewrite(h, &format!("orphan-{n}")).await;
            }
            let mut resumed = disk(dir.path(), 11, true);
            fill(&mut resumed, 1..=11).await;
            let (tail, rows) = tail_of(&resumed, resumed.agent.view_cut.seq.unwrap());
            assert_eq!(tail.before, 1);
            assert!(
                !rows
                    .iter()
                    .any(|row| matches!(row.event, LogEvent::HookApplied { .. }))
            );
            lookup_counts.push(rows.len());
        }
        assert_eq!(lookup_counts[0], lookup_counts[1]);
    }
}
