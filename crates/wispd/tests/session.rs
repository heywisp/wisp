#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "scripted-session helpers fail the test on setup, transport or assertion errors"
)]

#[path = "support/script.rs"]
mod script;
#[path = "../../wisp-protocol/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(target_os = "linux")]
use script::duplicate;
use script::{
    Ending, Raw, Script, WAIT, accepted, change, changed, end, end_with, event, hello, receipt,
    receipt_of, refused_change, reopening, text,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use wisp_client::link::{self as client, LinkEnd};
use wisp_protocol::Pair;
use wisp_protocol::link::{
    self, CONTRACT, Exe, HOST_FIRST, HOST_LAST, REQUEST_RANGE, ToClient, ToHost,
};
use wisp_protocol::settings::{SettingChange, SettingValue, names};
use wisp_protocol::{
    AgentEvent, ClientCommand, EARLIER_NOT_NEXT, ErrorKind, InputId, RejectKind, RequestId,
    SessionView, jsonl,
};
use wispd::Host;

const UNRECOGNIZED: &str = concat!(
    r#"{"type":"event","data":{"type":"rejected","reason":"this chat does not recognize that command"}}"#,
    "\n"
);

#[tokio::test]
async fn opening_orders_view_state_since_cut_and_live_and_preserves_an_input_before_its_turn() {
    let mut script = Script::new().await;
    let first = script.open().await;
    assert!(first.now.is_none());
    assert!(first.opening.start.is_some());
    assert_eq!(first.view.events, [AgentEvent::turn_started(1), end()]);
    assert_eq!(first.view.returned[0].id, Some(InputId("input-1".into())));
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let (sender, host) = tokio::io::duplex(128);
    let serving = tokio::spawn(wispd::serve(host, script.handle.clone()));
    let mut sender = Raw(BufReader::new(sender));
    let n = hello(&mut sender).await.first_request;
    sender.send(&ToHost::Command(change(n))).await;
    let own = script.changing().await;
    let refused = refused_change(n);
    let accepted = accepted("input-2", "hello");
    for event in [
        refused.clone(),
        refused_change(own),
        accepted.clone(),
        AgentEvent::turn_started(2),
        text("since"),
    ] {
        script.events.send(event).await.unwrap();
    }
    assert_eq!(
        sender.text().await,
        receipt_of(
            None,
            Some(n),
            None,
            Some(RejectKind::Other("settings".into()))
        )
    );
    hello(&mut sender).await;
    sender.send(&ToHost::Command(change(n))).await;
    let resent = script.changing().await;
    assert_ne!(resent, own);
    drop(sender);
    tokio::time::timeout(WAIT, serving).await.unwrap().unwrap();
    drop(script.hello().await);
    script.events.send(refused_change(resent)).await.unwrap();
    let (opening, _) = reopening(&script).await;
    let request = script.describe().await;
    let state = AgentEvent::AgentsSnapshot {
        request: None,
        agents: vec![],
    };
    script
        .snapshot(request, SessionView::default(), vec![state.clone()])
        .await;
    let mut link = opening.await.unwrap();
    assert!(link.opening.start.is_none());
    assert!(link.now.is_some());
    for expected in [
        state.clone(),
        refused,
        accepted,
        AgentEvent::turn_started(2),
        text("since"),
    ] {
        assert_eq!(event(&mut link).await, expected);
    }
    script.events.send(text("live")).await.unwrap();
    assert_eq!(event(&mut link).await, text("live"));
    script.close(&mut link, false).await;

    let window_open = jsonl::line(&ToClient::WindowOpen).unwrap();
    let state_frame = ToClient::event(state.clone());
    for (ending, trailing_window_open) in [
        (Ending::Completed, false),
        (Ending::Cancelled, false),
        (Ending::Error(ErrorKind::Server), false),
        (Ending::CompletedUnknownUsage, true),
    ] {
        let view = SessionView {
            events: vec![AgentEvent::turn_started(1), end_with(ending)],
            ..Default::default()
        };
        let mut script = Script::with(view.clone(), 16, Host::new).await;
        let mut first = script.window().await;
        if trailing_window_open {
            assert_eq!(first.text().await, window_open);
        }
        let live = text("live");
        script.events.send(live.clone()).await.unwrap();
        let live = ToClient::event(live);
        assert_eq!(first.next::<ToClient>().await, live);
        drop(first);
        assert_eq!(script.command().await, ClientCommand::WindowGone);
        let mut second = script.hello().await;
        second.send(&ToHost::Open).await;
        let request = script.describe().await;
        script.snapshot(request, view, vec![state.clone()]).await;
        assert!(matches!(
            second.next::<ToClient>().await,
            ToClient::Opened { .. }
        ));
        if trailing_window_open {
            assert_eq!(second.text().await, window_open);
        }
        assert_eq!(second.next::<ToClient>().await, state_frame);
        assert_eq!(second.next::<ToClient>().await, live);
        script.ended(&mut second).await;
    }
}

#[tokio::test]
async fn a_second_window_takes_the_chat_without_resetting_its_live_state() {
    let mut script = Script::new().await;
    let mut first = script.open().await;
    let connection = script.connection(8).await;
    assert!(connection.welcome.window);
    let second = tokio::spawn(async move { client::open(connection).await.unwrap() });
    let request = script.describe().await;
    assert_eq!(request, HOST_FIRST);
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    let mut second = second.await.unwrap();
    tokio::time::timeout(WAIT, first.ended.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*first.ended.borrow(), Some(LinkEnd::Taken));
    second
        .channels
        .commands
        .send(ClientCommand::Cancel)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::Cancel);
    script.close(&mut second, false).await;
}

fn ask(before: u64, request: u64) -> ClientCommand {
    ClientCommand::DescribeEarlier {
        request: RequestId(request),
        before,
    }
}

fn page_edge(earlier: u64) -> SessionView {
    SessionView {
        earlier: Some(earlier),
        pages: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_live_window_skips_the_history_and_never_takes_another_window() {
    let mut script = Script::new().await;
    let cancel = ToHost::Command(ClientCommand::Cancel);
    let mut window = script.hello().await;
    window.send(&ToHost::OpenLive).await;
    assert_eq!(window.next::<ToClient>().await, ToClient::OpenedLive);
    window.send(&ToHost::Command(ask(1, 9))).await;
    assert_eq!(
        window.next::<ToClient>().await,
        ToClient::event(AgentEvent::refused(RequestId(9), EARLIER_NOT_NEXT))
    );
    assert!(script.commands.try_recv().is_err());
    window.send(&cancel).await;
    assert_eq!(script.command().await, ClientCommand::Cancel);
    script.events.send(text("live")).await.unwrap();
    assert_eq!(
        window.next::<ToClient>().await,
        ToClient::event(text("live"))
    );
    let mut second = script.hello().await;
    second.send(&ToHost::OpenLive).await;
    assert_eq!(second.next::<ToClient>().await, ToClient::WindowOpen);
    second.send(&cancel).await;
    let rejected = second.next::<ToClient>().await;
    assert!(
        matches!(&rejected, ToClient::Event(event) if matches!(event.as_ref(), AgentEvent::Rejected { .. }))
    );
    window.send(&ToHost::OpenLive).await;
    assert_eq!(window.next::<ToClient>().await, ToClient::WindowOpen);
    window.send(&cancel).await;
    assert_eq!(script.command().await, ClientCommand::Cancel);
    let (opening, _) = reopening(&script).await;
    assert_eq!(window.next::<ToClient>().await, ToClient::Taken);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let request = script.describe().await;
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    let mut link = opening.await.unwrap();
    assert!(link.opening.start.is_none());
    script.close(&mut link, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_second_connection_sends_an_input_and_the_window_keeps_the_chat() {
    let mut script = Script::new().await;
    let mut window = script.open().await;
    assert_eq!(heard(&mut script).await, ClientCommand::WindowGone);
    assert_eq!(heard(&mut script).await, ClientCommand::WindowOpened);
    let mut sender = script.hello().await;
    sender
        .line(concat!(
            r#"{"type":"command","data":{"type":"send","mode":"queue","id":"in-1","text":"first"}}"#,
            "\n"
        ))
        .await;
    assert_eq!(
        script.command().await,
        ClientCommand::queue("in-1", "first")
    );
    let other = accepted("in-1", "another input");
    script.events.send(other.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, other);
    hello(&mut sender).await;
    let answer = accepted("in-1", "first");
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, answer);
    assert_eq!(
        sender.text().await,
        "{\"type\":\"receipt\",\"data\":{\"id\":\"in-1\"}}\n"
    );
    script.events.send(text("unrelated")).await.unwrap();
    assert_eq!(event(&mut window).await, text("unrelated"));
    let second = ClientCommand::queue("in-2", "second");
    sender.send(&ToHost::Command(second.clone())).await;
    assert_eq!(script.command().await, second);
    let refused = AgentEvent::Rejected {
        reason: "too many inputs for <child>/task".into(),
        id: Some(InputId("in-2".into())),
        kind: Some(RejectKind::TooMany),
        request: None,
    };
    script.events.send(refused.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, refused);
    assert_eq!(
        sender.text().await,
        "{\"type\":\"receipt\",\"data\":{\"id\":\"in-2\",\"refused\":\"too_many\"}}\n"
    );
    window
        .channels
        .commands
        .send(ClientCommand::CheckProcesses)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::CheckProcesses);
    assert!(script.window.try_recv().is_err());
    script.close(&mut window, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_second_connection_changes_settings_and_releases_and_the_window_keeps_the_chat() {
    let mut script = Script::new().await;
    let mut window = script.window().await;
    assert_eq!(heard(&mut script).await, ClientCommand::WindowGone);
    assert_eq!(heard(&mut script).await, ClientCommand::WindowOpened);
    let mut sender = Raw::connect(&script.path).await;
    let first = hello(&mut sender).await.first_request;

    window.send(&ToHost::Command(change(first))).await;
    assert_eq!(script.command().await, change(first));
    let line = format!(
        concat!(
            r#"{{"type":"command","data":{{"type":"change_settings","request":{},"changes":[{{"target":{{"name":"effort"}},"value":{{"kind":"text","text":"high"}}}},{{"target":{{"name":"endpoint"}},"value":{{"kind":"text","text":"direct"}}}},{{"target":{{"name":"model"}},"value":{{"kind":"text","text":"claude-sonnet-5-5"}}}}]}}}}"#,
            "\n"
        ),
        first.0
    );
    sender.line(&line).await;
    let own = script.changing().await;
    sender.line(&line).await;
    assert_eq!(
        sender.text().await,
        format!(
            "{{\"type\":\"receipt\",\"data\":{{\"request\":{},\"refused\":\"busy\"}}}}\n",
            first.0
        )
    );
    let refused = refused_change(first);
    script.events.send(refused.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(refused));
    hello(&mut sender).await;
    let answer = changed(own);
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(answer));
    assert_eq!(
        sender.text().await,
        format!(
            concat!(
                r#"{{"type":"receipt","data":{{"request":{},"selection":{{"endpoint":"env","model":"claude-sonnet-5-5","effort":"high"}}}}}}"#,
                "\n"
            ),
            first.0
        )
    );

    let second = RequestId(first.0 + 1);
    sender.send(&ToHost::Command(change(second))).await;
    let own = script.changing().await;
    window.send(&ToHost::Command(change(second))).await;
    assert_eq!(script.command().await, change(second));
    let answer = changed(second);
    script.events.send(refused_change(own)).await.unwrap();
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(answer));
    assert_eq!(
        sender.text().await,
        format!(
            "{{\"type\":\"receipt\",\"data\":{{\"request\":{},\"refused\":\"settings\"}}}}\n",
            second.0
        )
    );

    let third = RequestId(second.0 + 1);
    sender.send(&ToHost::Command(change(third))).await;
    let mut answer = changed(script.changing().await);
    let AgentEvent::SettingsChanged {
        endpoint,
        model,
        effort,
        ..
    } = &mut answer
    else {
        unreachable!()
    };
    *endpoint = "sk-ant-api03-canCANARYer01".into();
    *model = "sk-ant-api03-CANARYMODEL0000".into();
    *effort = wisp_protocol::Effort::Low;
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(answer));
    let masked = "(looks like a key, not shown)";
    assert_eq!(
        sender.next::<ToClient>().await,
        ToClient::Receipt {
            id: None,
            request: Some(third),
            selection: Some(Pair {
                endpoint: masked.into(),
                model: masked.into(),
                effort: wisp_protocol::Effort::Low,
            }),
            refused: None,
        }
    );

    sender
        .line("{\"type\":\"command\",\"data\":{\"type\":\"release\"}}\n")
        .await;
    assert_eq!(sender.text().await, "{\"type\":\"receipt\",\"data\":{}}\n");
    assert_eq!(script.command().await, ClientCommand::Release);
    let unheld = AgentEvent::InputUnheld {
        ids: vec![InputId("in-1".into())],
        front: false,
    };
    script.events.send(unheld.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(unheld));

    for command in [
        ClientCommand::Child {
            agent: wisp_protocol::AgentPath::root(),
            command: Box::new(ClientCommand::DescribeSettings {
                request: HOST_FIRST,
            }),
        },
        change(HOST_LAST),
    ] {
        window.send(&ToHost::Command(command)).await;
        assert_eq!(window.text().await, UNRECOGNIZED);
    }
    window
        .send(&ToHost::Command(ClientCommand::CheckProcesses))
        .await;
    assert_eq!(script.command().await, ClientCommand::CheckProcesses);
    assert!(script.window.try_recv().is_err());
    hello(&mut sender).await;
    script.ended(&mut window).await;
}

#[tokio::test]
async fn commands_sent_with_no_window_are_answered_and_others_are_not_taken() {
    let mut script = Script::new().await;
    let mut sender = Raw::connect(&script.path).await;
    let first = hello(&mut sender).await.first_request;
    sender
        .line(concat!(
            r#"{"type":"command","data":{"type":"send","mode":"queue","id":"in-1","text":"edit","replaces":"input-1"}}"#,
            "\n"
        ))
        .await;
    assert_eq!(sender.text().await, UNRECOGNIZED);
    let images = serde_json::from_str(include_str!(
        "../../wisp-protocol/tests/fixtures/command_send_images.json"
    ))
    .unwrap();
    sender.send(&ToHost::Command(images)).await;
    assert_eq!(sender.text().await, UNRECOGNIZED);
    let ClientCommand::ChangeSettings { changes, .. } = change(first) else {
        unreachable!()
    };
    for command in [
        ClientCommand::ChangeSettings {
            request: first,
            changes,
            save: true,
        },
        ClientCommand::ChangeSettings {
            request: first,
            changes: vec![
                SettingChange::named(names::CACHE_TTL, SettingValue::Text("5m".into())).unwrap(),
            ],
            save: false,
        },
        ClientCommand::AnswerProviderSwitch {
            request: first,
            changes: vec![],
            follow: vec![],
            accept_api: false,
        },
        change(HOST_FIRST),
        change(HOST_LAST),
    ] {
        sender.send(&ToHost::Command(command)).await;
        assert_eq!(sender.text().await, UNRECOGNIZED);
    }
    let plain = ClientCommand::queue("in-2", "plain");
    sender.send(&ToHost::Command(plain.clone())).await;
    assert_eq!(script.command().await, plain);
    script.events.send(accepted("in-2", "plain")).await.unwrap();
    assert_eq!(sender.text().await, receipt("in-2", None));
    sender.send(&ToHost::Command(change(first))).await;
    let own = script.changing().await;
    sender.send(&ToHost::Command(ClientCommand::Release)).await;
    assert_eq!(sender.text().await, receipt_of(None, None, None, None));
    assert_eq!(script.command().await, ClientCommand::Release);
    sender.send(&ToHost::Open).await;
    let request = script.describe().await;
    assert_eq!(request, RequestId(own.0 - 1));
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    assert!(matches!(
        sender.next::<ToClient>().await,
        ToClient::Opened { .. }
    ));
    assert_eq!(
        sender.next::<ToClient>().await,
        ToClient::event(accepted("in-2", "plain"))
    );
    sender.send(&ToHost::Command(change(first))).await;
    assert_eq!(script.command().await, change(first));
    let refused = refused_change(first);
    script.events.send(refused.clone()).await.unwrap();
    assert_eq!(sender.next::<ToClient>().await, ToClient::event(refused));
    script.events.send(refused_change(own)).await.unwrap();
    script.events.send(text("after")).await.unwrap();
    assert_eq!(
        sender.text().await,
        receipt_of(
            None,
            Some(first),
            None,
            Some(RejectKind::Other("settings".into()))
        )
    );
    assert_eq!(
        sender.next::<ToClient>().await,
        ToClient::event(text("after"))
    );
}

#[tokio::test]
async fn an_input_past_the_backlog_is_refused_with_its_id() {
    let script = Script::new().await;
    let mut sender = Raw::connect(&script.path).await;
    let first = hello(&mut sender).await.first_request;
    let ids: Vec<_> = (1..=200).map(|n| format!("in-{n}")).collect();
    for id in &ids {
        sender
            .send(&ToHost::Command(ClientCommand::queue(id, "waiting")))
            .await;
    }
    let line = sender.text().await;
    let Some(ToClient::Receipt { id: Some(id), .. }) = link::read(&line) else {
        panic!("expected a receipt, got {line:?}");
    };
    assert!(ids.contains(&id.0));
    let expected = receipt(id.as_str(), Some(RejectKind::Other("busy".into())));
    assert_eq!(line, expected);
    sender.send(&ToHost::Command(ClientCommand::Release)).await;
    sender.send(&ToHost::Command(change(first))).await;
    let keyless = "{\"type\":\"receipt\",\"data\":{\"refused\":\"busy\"}}\n";
    for _ in 1..ids.len() {
        let line = sender.text().await;
        if line == keyless {
            assert_eq!(
                sender.text().await,
                receipt_of(
                    None,
                    Some(first),
                    None,
                    Some(RejectKind::Other("busy".into()))
                )
            );
            return;
        }
        let Some(ToClient::Receipt { id: Some(id), .. }) = link::read(&line) else {
            panic!("expected a send or release receipt, got {line:?}");
        };
        assert!(ids.contains(&id.0));
        assert_eq!(
            line,
            receipt(id.as_str(), Some(RejectKind::Other("busy".into())))
        );
    }
    panic!("expected a keyless busy receipt");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_input_id_is_held_for_its_first_sender_until_the_chat_answers() {
    let mut script = Script::new().await;
    let mut window = script.open().await;
    let mut first = script.hello().await;
    let mut second = script.hello().await;
    let a = ClientCommand::queue("in-1", "first");
    let b = ClientCommand::queue("in-1", "second");
    first.send(&ToHost::Command(a.clone())).await;
    assert_eq!(script.command().await, a);
    let busy = RejectKind::Other("busy".into());
    let in_1_busy = receipt("in-1", Some(busy.clone()));
    second.send(&ToHost::Command(b.clone())).await;
    assert_eq!(second.text().await, in_1_busy);
    first.0.shutdown().await.unwrap();
    assert!(
        tokio::time::timeout(WAIT, first.0.fill_buf())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    drop(first);
    second.send(&ToHost::Command(b.clone())).await;
    assert_eq!(second.text().await, in_1_busy);
    let answer = accepted("in-1", "first");
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, answer);
    second.send(&ToHost::Command(b.clone())).await;
    assert_eq!(script.command().await, b);
    let duplicate = duplicate("in-1");
    script.events.send(duplicate.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, duplicate);
    assert_eq!(
        second.text().await,
        receipt("in-1", Some(RejectKind::Duplicate))
    );

    let mut third = script.hello().await;
    let b = ClientCommand::queue("in-2", "from the second sender");
    second.send(&ToHost::Command(b.clone())).await;
    assert_eq!(script.command().await, b);
    third
        .send(&ToHost::Command(ClientCommand::queue(
            "in-2",
            "from the third sender",
        )))
        .await;
    assert_eq!(third.text().await, receipt("in-2", Some(busy)));
    let answer = accepted("in-2", "from the second sender");
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, answer);
    assert_eq!(second.text().await, receipt("in-2", None));
    let c = ClientCommand::queue("in-3", "third");
    third.send(&ToHost::Command(c.clone())).await;
    assert_eq!(script.command().await, c);
    let answer = accepted("in-3", "third");
    script.events.send(answer.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, answer);
    assert_eq!(third.text().await, receipt("in-3", None));
    hello(&mut second).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_window_send_holds_its_id_and_is_answered_once() {
    let mut script = Script::new().await;
    let mut window = script.window().await;
    let mut sender = script.hello().await;
    let command = ClientCommand::queue("in-1", "window");
    window.send(&ToHost::Command(command.clone())).await;
    window
        .send(&ToHost::Command(ClientCommand::queue("in-1", "again")))
        .await;
    assert_eq!(script.command().await, command);
    let busy = RejectKind::Other("busy".into());
    assert_eq!(
        window.next::<ToClient>().await,
        ToClient::event(AgentEvent::Rejected {
            reason: "the chat is busy; send that command again".into(),
            id: Some(InputId("in-1".into())),
            kind: Some(busy.clone()),
            request: None,
        })
    );
    let other = ClientCommand::queue("in-1", "other");
    sender.send(&ToHost::Command(other.clone())).await;
    assert_eq!(sender.text().await, receipt("in-1", Some(busy)));
    for answer in [accepted("in-1", "window"), text("after")] {
        script.events.send(answer.clone()).await.unwrap();
        assert_eq!(window.next::<ToClient>().await, ToClient::event(answer));
    }
    sender.send(&ToHost::Command(other.clone())).await;
    assert_eq!(script.command().await, other);
    let duplicate = duplicate("in-1");
    script.events.send(duplicate.clone()).await.unwrap();
    assert_eq!(window.next::<ToClient>().await, ToClient::event(duplicate));
    assert_eq!(
        sender.text().await,
        receipt("in-1", Some(RejectKind::Duplicate))
    );
}

#[tokio::test]
async fn hello_and_a_frameless_probe_do_not_take_a_window_or_step_it_out_of_a_terminal() {
    let mut script = Script::new().await;
    let mut link = script.open().await;
    link.channels
        .commands
        .send(ClientCommand::AttachProcess { id: 1, size: None })
        .await
        .unwrap();
    assert!(matches!(
        script.command().await,
        ClientCommand::AttachProcess { id: 1, .. }
    ));
    let hello = client::connect(&script.path, 8, false).await.unwrap();
    assert!(hello.welcome.window);
    assert_eq!(hello.welcome.folder, PathBuf::from("/work/project"));
    drop(hello);
    drop(UnixStream::connect(&script.path).await.unwrap());
    link.channels
        .commands
        .send(ClientCommand::CheckProcesses)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::CheckProcesses);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), script.commands.recv())
            .await
            .is_err()
    );
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn leaving_clears_the_window_and_reopening_uses_a_new_request_range() {
    let mut script = Script::new().await;
    let first = script.open().await;
    let range = first.welcome.first_request.0;
    assert!(!first.welcome.window);
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let probe = client::connect(&script.path, 7, false).await.unwrap();
    assert!(!probe.welcome.window);
    assert!(probe.welcome.first_request.0 >= range + REQUEST_RANGE);
    let (opening, range2) = reopening(&script).await;
    let request = script.describe().await;
    assert!(request.0 > range2.0 + REQUEST_RANGE);
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    let mut link = opening.await.unwrap();
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn end_and_forced_end_close_commands_and_wait_until_the_store_is_released() {
    for forced in [false, true] {
        let mut script = Script::new().await;
        let mut link = script.open().await;
        script.close(&mut link, forced).await;
    }
}

#[tokio::test]
async fn an_external_quit_cannot_end_a_window_opened_after_hello() {
    let mut script = Script::new().await;
    let mut quitter = script.connection(8).await;
    assert!(!quitter.welcome.window);
    let mut window = script.open().await;
    assert_eq!(
        tokio::time::timeout(WAIT, quitter.end_if_windowless())
            .await
            .unwrap()
            .unwrap(),
        None
    );
    window
        .channels
        .commands
        .send(ClientCommand::Cancel)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::Cancel);
    script.close(&mut window, false).await;
}

#[tokio::test]
async fn a_restart_relays_its_rows_then_announces_the_restart_before_the_saved_end() {
    for restart in [false, true] {
        let mut script = Script::new().await;
        let mut peer = script.connection(8).await;
        assert!(peer.welcome.restart);
        let mut sender = Raw::connect(&script.path).await;
        let first = hello(&mut sender).await.first_request;
        sender.send(&ToHost::Command(change(first))).await;
        let own = script.changing().await;
        let mut window = script.hello().await;
        window.send(&ToHost::Open).await;
        let request = script.describe().await;
        script
            .snapshot(request, SessionView::default(), vec![])
            .await;
        assert!(matches!(
            window.next::<ToClient>().await,
            ToClient::Opened { .. }
        ));
        if restart {
            peer.restart(true).await.unwrap();
            assert_eq!(script.command().await, ClientCommand::GetReady { on: true });
            for fixture in [
                "event_restart_getting_ready.json",
                "event_restart_ready.json",
            ] {
                let event: AgentEvent =
                    serde_json::from_str(&support::fixture_text(fixture)).unwrap();
                script.events.send(event.clone()).await.unwrap();
                assert_eq!(peer.next().await.unwrap(), ToClient::event(event.clone()));
                assert_eq!(window.next::<ToClient>().await, ToClient::event(event));
            }
        } else {
            window.send(&ToHost::End { forced: false }).await;
        }
        assert!(
            tokio::time::timeout(WAIT, &mut script.ending)
                .await
                .unwrap()
                .unwrap()
                .0
        );
        assert!(script.commands.recv().await.is_none());
        let withdrawn = |id: &str| AgentEvent::InputWithdrawn {
            ids: vec![InputId(id.into())],
            by: wisp_protocol::WithdrawnBy::SessionEnded,
        };
        let early = withdrawn("tui-2");
        script.events.send(early.clone()).await.unwrap();
        tokio::task::yield_now().await;
        let queued = withdrawn("tui-3");
        script.events.send(queued.clone()).await.unwrap();
        let selection = changed(own);
        script.events.send(selection.clone()).await.unwrap();
        script.saved.take().unwrap().send(true).unwrap();
        let terminal = if restart {
            let AgentEvent::SettingsChanged {
                endpoint,
                model,
                effort,
                ..
            } = &selection
            else {
                unreachable!()
            };
            let pair = Pair {
                endpoint: endpoint.clone(),
                model: model.clone(),
                effort: *effort,
            };
            for event in [early, queued, selection] {
                assert_eq!(window.next::<ToClient>().await, ToClient::event(event));
            }
            assert_eq!(
                sender.text().await,
                receipt_of(None, Some(first), Some(pair), None)
            );
            vec![ToClient::Restarting, ToClient::Ended { saved: true }]
        } else {
            vec![ToClient::Ended { saved: true }]
        };
        for expected in terminal {
            assert_eq!(
                tokio::time::timeout(WAIT, peer.next())
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
            assert_eq!(window.next::<ToClient>().await, expected);
            assert_eq!(sender.next::<ToClient>().await, expected);
        }
        assert!(!script.path.exists());
        assert!((&mut script.host).await.unwrap());
    }
}

#[tokio::test]
async fn a_window_opened_while_finishing_gets_the_live_row_but_none_after_a_cancel() {
    for cancelled_event in [false, true] {
        let mut script = Script::new().await;
        if !cancelled_event {
            drop(script.open().await);
            assert_eq!(script.command().await, ClientCommand::WindowGone);
        }
        let mut peer = script.connection(8).await;
        peer.restart(true).await.unwrap();
        assert_eq!(script.command().await, ClientCommand::GetReady { on: true });
        let finishing: AgentEvent =
            serde_json::from_str(&support::fixture_text("event_restart_getting_ready.json"))
                .unwrap();
        script.events.send(finishing.clone()).await.unwrap();
        assert_eq!(peer.next().await.unwrap(), ToClient::event(finishing));
        let mut first = if cancelled_event {
            script.open().await
        } else {
            let (opening, _) = reopening(&script).await;
            let request = script.describe().await;
            script
                .snapshot(request, SessionView::default(), vec![])
                .await;
            opening.await.unwrap()
        };
        let AgentEvent::Restart { state, open } = event(&mut first).await else {
            panic!("the window missed the live restart row")
        };
        assert_eq!(state, wisp_protocol::RestartState::GettingReady);
        assert_eq!(open.len(), 1);
        assert!(open[0].running_ms >= 1250);
        if cancelled_event {
            let cancelled = AgentEvent::Restart {
                state: wisp_protocol::RestartState::Cancelled,
                open: Vec::new(),
            };
            script.events.send(cancelled.clone()).await.unwrap();
            assert_eq!(event(&mut first).await, cancelled);
        } else {
            drop(peer);
            assert_eq!(
                script.command().await,
                ClientCommand::GetReady { on: false }
            );
        }
        drop(first);
        assert_eq!(script.command().await, ClientCommand::WindowGone);
        let (opening, _) = reopening(&script).await;
        let request = script.describe().await;
        script
            .snapshot(request, SessionView::default(), vec![])
            .await;
        let mut reopened = opening.await.unwrap();
        script.events.send(text("after the cancel")).await.unwrap();
        assert_eq!(event(&mut reopened).await, text("after the cancel"));
        script.close(&mut reopened, false).await;
    }
}

#[tokio::test]
async fn leaving_the_restart_cancels_getting_ready_without_ending_the_chat() {
    let mut script = Script::new().await;
    let mut window = script.open().await;
    let mut peer = script.connection(8).await;
    peer.restart(true).await.unwrap();
    assert_eq!(script.command().await, ClientCommand::GetReady { on: true });
    drop(peer);
    assert_eq!(
        script.command().await,
        ClientCommand::GetReady { on: false }
    );
    let cancelled = AgentEvent::Restart {
        state: wisp_protocol::RestartState::Cancelled,
        open: vec![],
    };
    script.events.send(cancelled.clone()).await.unwrap();
    assert_eq!(event(&mut window).await, cancelled);
    window
        .channels
        .commands
        .send(ClientCommand::Cancel)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::Cancel);
    script.close(&mut window, false).await;
}

#[tokio::test]
async fn restarting_now_ends_without_waiting_for_a_ready_report() {
    let mut script = Script::new().await;
    let mut peer = script.connection(8).await;
    peer.restart(false).await.unwrap();
    assert!(
        tokio::time::timeout(WAIT, &mut script.ending)
            .await
            .unwrap()
            .unwrap()
            .0
    );
    assert!(script.commands.recv().await.is_none());
    script.saved.take().unwrap().send(true).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, peer.next())
            .await
            .unwrap()
            .unwrap(),
        ToClient::Restarting
    );
    assert_eq!(
        tokio::time::timeout(WAIT, peer.next())
            .await
            .unwrap()
            .unwrap(),
        ToClient::Ended { saved: true }
    );
    assert!((&mut script.host).await.unwrap());
}

#[tokio::test]
async fn a_window_cannot_park_its_chat_and_another_peer_cannot_take_over_a_restart() {
    let mut script = Script::new().await;
    let mut window = script.open().await;
    for on in [true, false] {
        window
            .channels
            .commands
            .send(ClientCommand::GetReady { on })
            .await
            .unwrap();
        assert!(matches!(
            event(&mut window).await,
            AgentEvent::Rejected { .. }
        ));
    }
    let mut peer = script.connection(8).await;
    peer.restart(true).await.unwrap();
    assert_eq!(script.command().await, ClientCommand::GetReady { on: true });
    let mut other = script.connection(8).await;
    for wait in [true, false] {
        other.restart(wait).await.unwrap();
        assert!(
            matches!(tokio::time::timeout(WAIT, other.next()).await.unwrap().unwrap(), ToClient::Event(event) if matches!(*event, AgentEvent::Rejected { .. }))
        );
    }
    drop(peer);
    assert_eq!(
        script.command().await,
        ClientCommand::GetReady { on: false }
    );
    script.close(&mut window, false).await;
}

#[tokio::test]
async fn conditional_quit_falls_back_for_an_old_host_without_ending_its_window() {
    for (window, saved) in [(false, true), (false, false), (true, false)] {
        let (stream, peer) = tokio::io::duplex(4096);
        let host = tokio::spawn(async move {
            let mut raw = Raw(BufReader::new(peer));
            assert!(matches!(raw.next::<ToHost>().await, ToHost::Hello { .. }));
            let ToClient::Welcome(mut welcome) =
                serde_json::from_str(&support::fixture_text("link_welcome.json")).unwrap()
            else {
                panic!("expected Welcome");
            };
            welcome.window = window;
            let mut frame = serde_json::to_value(ToClient::Welcome(welcome)).unwrap();
            frame["data"].as_object_mut().unwrap().remove("restart");
            raw.send(&frame).await;
            assert_eq!(raw.next::<ToHost>().await, ToHost::EndIfWindowless);
            raw.send(&ToClient::event(AgentEvent::rejected(
                "placeholder refusal",
            )))
            .await;
            if !window {
                assert_eq!(raw.next::<ToHost>().await, ToHost::End { forced: false });
                raw.send(&ToClient::Ended { saved }).await;
            }
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(WAIT, raw.0.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        });
        let mut quitter = client::handshake(stream, 8, false).await.unwrap();
        assert!(!quitter.welcome.restart);
        assert_eq!(
            tokio::time::timeout(WAIT, quitter.end_if_windowless())
                .await
                .unwrap()
                .unwrap(),
            (!window).then_some(saved)
        );
        drop(quitter);
        host.await.unwrap();
    }
}

#[tokio::test]
async fn end_from_a_client_that_never_opened_is_answered_and_another_contract_can_still_end() {
    for (contract, frame, saved) in [
        (CONTRACT, ToHost::End { forced: false }, true),
        (CONTRACT + 1, ToHost::End { forced: false }, true),
        (CONTRACT, ToHost::EndIfWindowless, true),
        (CONTRACT, ToHost::EndIfWindowless, false),
    ] {
        let mut script = Script::new().await;
        let mut raw = Raw::connect(&script.path).await;
        raw.send(&ToHost::Hello {
            contract,
            build: 8,
            tail: false,
        })
        .await;
        match raw.next::<ToClient>().await {
            ToClient::Welcome(welcome) => assert!(!welcome.window),
            ToClient::Refused {
                contract: actual, ..
            } => assert_eq!(actual, CONTRACT),
            other => panic!("{other:?}"),
        }
        raw.send(&frame).await;
        let (requested, forced) = tokio::time::timeout(WAIT, &mut script.ending)
            .await
            .unwrap()
            .unwrap();
        assert!(requested && !*forced.borrow());
        assert!(script.commands.recv().await.is_none());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), raw.next::<ToClient>())
                .await
                .is_err()
        );
        script.saved.take().unwrap().send(saved).unwrap();
        assert_eq!(raw.next::<ToClient>().await, ToClient::Ended { saved });
    }
}

#[tokio::test]
async fn a_later_forced_end_reaches_the_shutdown_wait() {
    let mut script = Script::new().await;
    let mut raw = Raw::connect(&script.path).await;
    raw.send(&ToHost::End { forced: false }).await;
    let (_, mut forced) = tokio::time::timeout(WAIT, &mut script.ending)
        .await
        .unwrap()
        .unwrap();
    raw.send(&ToHost::End { forced: true }).await;
    tokio::time::timeout(WAIT, forced.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(*forced.borrow());
    script.saved.take().unwrap().send(false).unwrap();
    assert_eq!(
        raw.next::<ToClient>().await,
        ToClient::Ended { saved: false }
    );
}

#[tokio::test]
async fn a_listed_agent_is_not_spawned_twice_and_private_sign_in_stays_with_its_window() {
    for (wrapped, through_daemon) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut script = Script::new().await;
        let daemon = wispd::daemon::Daemon::new(
            &script._scratch.root,
            |_, _| async { Ok((None, async {})) },
            |_| false,
        )
        .unwrap();
        let (ready, bound) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let daemon = tokio::spawn(daemon.run(
            move |path| {
                ready.send(path.to_owned()).unwrap();
            },
            async {
                let _ = stopped.await;
            },
        ));
        let daemon_path = bound.await.unwrap();
        if through_daemon {
            script.daemon = Some(daemon_path);
        }
        let mut first = script.open().await;
        let request = first.welcome.first_request;
        let spawn: AgentEvent =
            serde_json::from_str(&support::fixture_text("event_agent_spawned.json")).unwrap();
        let private = AgentEvent::SubscriptionAuth {
            event: wisp_protocol::subscription_auth::AuthEvent {
                request,
                outcome: wisp_protocol::subscription_auth::AuthOutcome::Challenge {
                    challenge: wisp_protocol::subscription_auth::PrivateChallenge {
                        login: request,
                        provider: wisp_protocol::subscription_auth::SubscriptionProvider::Claude,
                        alias: "work".into(),
                        kind: wisp_protocol::subscription_auth::ChallengeKind::ManualCode,
                        authorization_url: wisp_protocol::Secret::new("CANARY-SIGN-IN"),
                        expires_in_secs: 60,
                        opened: false,
                    },
                },
            },
        };
        let private = if wrapped {
            AgentEvent::Agent {
                agent: wisp_protocol::AgentPath::new("/worker"),
                event: Box::new(private),
            }
        } else {
            private
        };
        for expected in [spawn.clone(), private.clone()] {
            script.events.send(expected.clone()).await.unwrap();
            assert_eq!(event(&mut first).await, expected);
        }
        drop(first);
        assert_eq!(script.command().await, ClientCommand::WindowGone);
        let (opening, _) = reopening(&script).await;
        let request = script.describe().await;
        let AgentEvent::AgentSpawned { agent, .. } = spawn else {
            unreachable!()
        };
        let state = AgentEvent::AgentsSnapshot {
            request: None,
            agents: vec![agent],
        };
        script
            .snapshot(request, SessionView::default(), vec![state.clone()])
            .await;
        let mut link = opening.await.unwrap();
        assert_eq!(event(&mut link).await, state);
        script.events.send(private).await.unwrap();
        script.events.send(text("live")).await.unwrap();
        assert_eq!(event(&mut link).await, text("live"));
        script.close(&mut link, false).await;
        stop.send(()).unwrap();
        daemon.await.unwrap().unwrap();
        for folder in [
            script._scratch.root.join("run"),
            link::daemon_dir(&script._scratch.root),
        ] {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                if entry.file_type().unwrap().is_file() {
                    assert!(
                        !std::fs::read(entry.path())
                            .unwrap()
                            .windows(b"CANARY-SIGN-IN".len())
                            .any(|bytes| bytes == b"CANARY-SIGN-IN")
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn an_unknown_line_is_rejected_without_its_text_and_the_connection_stays_usable() {
    let mut script = Script::new().await;
    let mut raw = Raw::connect(&script.path).await;
    raw.line("{\"type\":\"future\",\"secret\":\"CANARY-UNKNOWN\"}\n")
        .await;
    let rejected = raw.text().await;
    assert_eq!(rejected, UNRECOGNIZED);
    assert!(!rejected.contains("CANARY"));
    raw.send(&ToHost::Hello {
        contract: CONTRACT,
        build: 7,
        tail: false,
    })
    .await;
    assert!(matches!(raw.next::<ToClient>().await, ToClient::Welcome(_)));
    script.ended(&mut raw).await;
}

#[tokio::test]
async fn an_exe_ask_gets_the_report_and_a_failed_one_closes() {
    let exe = Exe {
        pid: 4242,
        inode: 1835092,
        sha256: "ab".repeat(32),
        path: "/placeholder/wisp".into(),
    };
    let report = exe.clone();
    let script = Script::with(SessionView::default(), 16, |session| {
        Host::new(session).with_exe(move || Some(report.clone()))
    })
    .await;
    let mut raw = Raw::connect(&script.path).await;
    raw.send(&ToHost::Exe).await;
    assert_eq!(raw.text().await, UNRECOGNIZED);
    hello(&mut raw).await;
    raw.send(&ToHost::Exe).await;
    assert_eq!(raw.next::<ToClient>().await, ToClient::Exe(exe.clone()));
    let mut connection = script.connection(7).await;
    assert_eq!(connection.exe().await, Ok(Some(exe)));
    let failed = Script::with(SessionView::default(), 16, |session| {
        Host::new(session).with_exe(|| None)
    })
    .await;
    let mut connection = failed.connection(7).await;
    let closed = tokio::time::timeout(WAIT, connection.exe()).await.unwrap();
    assert!(closed.is_err(), "{closed:?}");
}

#[tokio::test]
async fn a_nonreading_client_never_blocks_the_session() {
    let mut script = Script::new().await;
    let mut raw = script.window().await;
    let numbered = |n| text(&format!("{n}:{}", "x".repeat(8192)));
    tokio::time::timeout(WAIT, async {
        for n in 0..512 {
            script.events.send(numbered(n)).await.unwrap();
        }
        script.events.send(end()).await.unwrap();
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1100), script.command())
            .await
            .is_err()
    );
    for n in 0..512 {
        assert_eq!(raw.next::<ToClient>().await, ToClient::event(numbered(n)));
    }
    assert_eq!(raw.next::<ToClient>().await, ToClient::event(end()));
    script.ended(&mut raw).await;
}

#[tokio::test]
async fn a_window_past_the_waiting_bound_is_closed_and_noted_once() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut script = Script::new().await;
        let _raw = script.window().await;
        let output = AgentEvent::ToolOutput {
            call_id: "call".into(),
            text: "x".repeat(8 << 20),
        };
        for _ in 0..(wispd::WAITING / (8 << 20) + 2) {
            script.events.send(output.clone()).await.unwrap();
        }
        assert_eq!(
            script.commands.recv().await,
            Some(ClientCommand::WindowGone)
        );
        let errors = std::fs::read_to_string(link::error_file(&script.path)).unwrap();
        let lines: Vec<_> = errors.lines().collect();
        assert_eq!(lines.len(), 1);
        let (time, words) = lines[0].split_once(' ').unwrap();
        assert_eq!(time.len(), 20);
        assert!(time.ends_with('Z'));
        assert!(time.parse::<jiff::Timestamp>().is_ok());
        assert_eq!(
            words,
            format!(
                "window closed: it stopped reading, and more than {} MiB was waiting for it",
                wispd::WAITING >> 20
            )
        );
        let probe = client::connect(&script.path, 7, false).await.unwrap();
        assert!(!probe.welcome.window);
        drop(probe);
        let mut raw = Raw::connect(&script.path).await;
        script.ended(&mut raw).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn replay_joins_deltas_and_caps_each_calls_and_processes_output_on_utf8_boundaries() {
    let mut script = Script::new().await;
    let first = script.open().await;
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    for item in [
        text("one"),
        text("two"),
        AgentEvent::ToolOutput {
            call_id: "a".into(),
            text: "é".repeat(40000),
        },
        AgentEvent::ToolOutput {
            call_id: "a".into(),
            text: "last".into(),
        },
        AgentEvent::ProcessOutput {
            id: 1,
            text: "z".repeat(70000),
            skipped: 0,
        },
        AgentEvent::ProcessOutput {
            id: 1,
            text: "last".into(),
            skipped: 0,
        },
    ] {
        script.events.send(item).await.unwrap();
    }
    let (opening, _) = reopening(&script).await;
    let request = script.describe().await;
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    let mut link = opening.await.unwrap();
    assert_eq!(event(&mut link).await, text("onetwo"));
    let AgentEvent::ToolOutput { text, .. } = event(&mut link).await else {
        unreachable!()
    };
    assert!(text.ends_with("last") && text.len() <= 65536);
    let AgentEvent::ProcessOutput { text, skipped, .. } = event(&mut link).await else {
        unreachable!()
    };
    assert_eq!(text.len(), 65536);
    assert!(text.ends_with("last") && skipped > 0);
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn a_tail_window_refuses_only_older_root_rewinds_until_a_full_takeover() {
    use wisp_protocol::{AgentPath, REWIND_EARLIER, RewindPoint};
    let rewind = |turn| ClientCommand::Rewind {
        to: RewindPoint::Turn { turn },
        request: RequestId(turn),
    };
    for invalidated in [false, true] {
        let mut script = Script::new().await;
        if invalidated {
            let mut windowless = script.hello().await;
            windowless
                .send(&ToHost::Command(ClientCommand::Release))
                .await;
            assert_eq!(script.command().await, ClientCommand::Release);
            assert!(matches!(
                windowless.next::<ToClient>().await,
                ToClient::Receipt { refused: None, .. }
            ));
        }
        let connection = script.connection_with_tail(7, true).await;
        let opening = tokio::spawn(client::open(connection));
        if !invalidated {
            let mut first = opening.await.unwrap().unwrap();
            assert!(first.now.is_none());
            assert_eq!(first.view.earlier, None);
            assert_eq!(first.view.events, [AgentEvent::turn_started(1), end()]);
            first.channels.commands.send(ask(1, 9)).await.unwrap();
            assert_eq!(
                event(&mut first).await,
                AgentEvent::refused(RequestId(9), EARLIER_NOT_NEXT)
            );
            assert!(script.commands.try_recv().is_err());
            first.channels.commands.send(rewind(1)).await.unwrap();
            assert_eq!(script.command().await, rewind(1));
            script.close(&mut first, false).await;
            continue;
        }
        let ClientCommand::DescribeSession {
            request,
            tail: true,
        } = script.command().await
        else {
            panic!("expected a tail request after invalidating the start view")
        };
        script.snapshot(request, page_edge(4), Vec::new()).await;
        let mut tail = opening.await.unwrap().unwrap();
        assert_eq!(tail.view.earlier, Some(4));
        for turn in [3, 4] {
            tail.channels.commands.send(rewind(turn)).await.unwrap();
            assert_eq!(
                event(&mut tail).await,
                AgentEvent::Rejected {
                    id: None,
                    request: Some(RequestId(turn)),
                    kind: Some(RejectKind::NotRewindable),
                    reason: REWIND_EARLIER.into()
                }
            );
            assert!(script.commands.try_recv().is_err());
        }
        let child = ClientCommand::Child {
            agent: AgentPath::new("/child"),
            command: Box::new(rewind(4)),
        };
        for command in [rewind(5), child] {
            tail.channels.commands.send(command.clone()).await.unwrap();
            assert_eq!(script.command().await, command);
        }
        for cursor in [3, 5] {
            tail.channels.commands.send(ask(cursor, 9)).await.unwrap();
            assert_eq!(
                event(&mut tail).await,
                AgentEvent::refused(RequestId(9), EARLIER_NOT_NEXT)
            );
            assert!(script.commands.try_recv().is_err());
        }
        let mut peer = script.hello().await;
        tail.channels.commands.send(ask(4, 9)).await.unwrap();
        let request = script.asked(4).await;
        tail.channels.commands.send(rewind(3)).await.unwrap();
        assert!(
            matches!(event(&mut tail).await, AgentEvent::Rejected { request: Some(RequestId(3)), reason, .. } if reason == REWIND_EARLIER)
        );
        tail.channels.commands.send(ask(4, 10)).await.unwrap();
        assert!(
            matches!(event(&mut tail).await, AgentEvent::Rejected { request: Some(RequestId(10)), reason, kind, .. } if reason == "the chat is busy; send that command again" && kind == Some(RejectKind::Other("busy".into())))
        );
        assert!(script.commands.try_recv().is_err());
        script.page(request, Some(2), vec![]).await;
        assert_eq!(
            event(&mut tail).await,
            AgentEvent::HistoryPage {
                answers: RequestId(9),
                view: page_edge(2)
            }
        );
        tail.channels.commands.send(rewind(3)).await.unwrap();
        assert_eq!(script.command().await, rewind(3));
        tail.channels.commands.send(rewind(2)).await.unwrap();
        assert!(
            matches!(event(&mut tail).await, AgentEvent::Rejected { request: Some(RequestId(2)), reason, .. } if reason == REWIND_EARLIER)
        );
        for (cursor, earlier) in [(4, Some(2)), (2, None), (2, None)] {
            tail.channels.commands.send(ask(cursor, 9)).await.unwrap();
            let request = script.asked(cursor).await;
            script.page(request, earlier, vec![]).await;
            assert_eq!(
                event(&mut tail).await,
                AgentEvent::HistoryPage {
                    answers: RequestId(9),
                    view: earlier.map_or_else(SessionView::default, page_edge)
                }
            );
        }
        tail.channels.commands.send(rewind(1)).await.unwrap();
        assert_eq!(script.command().await, rewind(1));
        tail.channels.commands.send(ask(4, 9)).await.unwrap();
        assert_eq!(
            event(&mut tail).await,
            AgentEvent::refused(RequestId(9), EARLIER_NOT_NEXT)
        );
        hello(&mut peer).await;
        let (opening, _) = reopening(&script).await;
        let request = script.describe().await;
        script
            .snapshot(request, SessionView::default(), Vec::new())
            .await;
        let mut full = opening.await.unwrap();
        script.events.send(text("new opening")).await.unwrap();
        assert_eq!(event(&mut full).await, text("new opening"));
        full.channels.commands.send(rewind(4)).await.unwrap();
        assert_eq!(script.command().await, rewind(4));
        script.close(&mut full, false).await;
    }
}

#[tokio::test]
async fn a_page_reaches_only_its_asker_and_can_be_asked_again() {
    use wisp_protocol::RewindPoint;

    let (built, mut building) = mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    let held = text("hold this page");
    let marker = held.clone();
    let mut script = Script::with(SessionView::default(), 16, |session| {
        Host::new(session).with_outbound(move |frames, publish| {
            if matches!(frames, [ToClient::Event(event)] if matches!(&**event,
                AgentEvent::HistoryPage { view, .. } if view.events.first() == Some(&marker)))
            {
                built.send(()).unwrap();
                gate.lock().unwrap().recv().unwrap();
            }
            publish(frames);
        })
    })
    .await;
    let _startup = script.open().await;
    let (first, _) = reopening(&script).await;
    let open = script.describe().await;
    script.snapshot(open, page_edge(10), vec![]).await;
    let first = first.await.unwrap();
    first.channels.commands.send(ask(10, 9)).await.unwrap();
    let stale = script.asked(10).await;
    let mut second = script.hello().await;
    second.send(&ToHost::Open).await;
    let open = script.describe().await;
    script.snapshot(open, page_edge(10), vec![]).await;
    assert!(matches!(
        second.next::<ToClient>().await,
        ToClient::Opened { .. }
    ));
    second.send(&ToHost::Command(ask(10, 9))).await;
    let own = script.asked(10).await;
    assert_ne!(own, stale);
    script.page(stale, Some(1), vec![]).await;
    script.events.send(refused_change(stale)).await.unwrap();
    script
        .events
        .send(refused_change(RequestId(9)))
        .await
        .unwrap();
    assert_eq!(
        second.next::<ToClient>().await,
        ToClient::event(refused_change(RequestId(9)))
    );
    let rewind = ClientCommand::Rewind {
        to: RewindPoint::Turn { turn: 11 },
        request: RequestId(15),
    };
    second.send(&ToHost::Command(rewind.clone())).await;
    assert_eq!(script.command().await, rewind);
    second.send(&ToHost::Command(ask(10, 14))).await;
    assert!(
        matches!(second.next::<ToClient>().await, ToClient::Event(event) if matches!(&*event, AgentEvent::Rejected { request: Some(RequestId(14)), reason, kind, .. } if reason == "the chat is busy; send that command again" && *kind == Some(RejectKind::Other("busy".into()))))
    );
    script.events.send(refused_change(own)).await.unwrap();
    assert_eq!(
        second.next::<ToClient>().await,
        ToClient::event(refused_change(RequestId(9)))
    );
    second.send(&ToHost::Command(ask(10, 9))).await;
    let own = script.asked(10).await;
    script
        .page(own, Some(5), vec![held, text(&"x".repeat(1 << 20))])
        .await;
    tokio::time::timeout(WAIT, building.recv())
        .await
        .unwrap()
        .unwrap();
    let (third, _) = reopening(&script).await;
    let open = script.describe().await;
    script.snapshot(open, page_edge(15), vec![]).await;
    release.send(()).unwrap();
    let mut third = third.await.unwrap();
    assert_eq!(event(&mut third).await, refused_change(RequestId(9)));
    third.channels.commands.send(ask(15, 9)).await.unwrap();
    let own = script.asked(15).await;
    assert!(
        matches!(second.next::<ToClient>().await, ToClient::Event(event) if matches!(&*event, AgentEvent::HistoryPage { answers: RequestId(9), view } if view.earlier == Some(5)))
    );
    assert_eq!(second.next::<ToClient>().await, ToClient::Taken);
    script.page(own, Some(8), vec![]).await;
    assert_eq!(
        event(&mut third).await,
        AgentEvent::HistoryPage {
            answers: RequestId(9),
            view: page_edge(8)
        }
    );
    third.channels.commands.send(ask(8, 9)).await.unwrap();
    script.asked(8).await;
    script.close(&mut third, false).await;
}

#[tokio::test]
async fn a_turn_ending_during_a_description_is_shown_and_one_in_the_view_is_shown_only_once() {
    for in_view in [false, true] {
        let mut script = Script::new().await;
        let first = script.open().await;
        drop(first);
        assert_eq!(script.command().await, ClientCommand::WindowGone);
        let (opening, _) = reopening(&script).await;
        let request = script.describe().await;
        let turn = vec![
            AgentEvent::turn_started(2),
            text("placeholder answer"),
            end(),
        ];
        for event in &turn {
            script.events.send(event.clone()).await.unwrap();
        }
        script
            .snapshot(
                request,
                SessionView {
                    events: if in_view { turn.clone() } else { vec![] },
                    ..Default::default()
                },
                vec![],
            )
            .await;
        let mut link = opening.await.unwrap();
        let mut shown = link.view.events.clone();
        script.events.send(text("live")).await.unwrap();
        loop {
            let next = event(&mut link).await;
            if next == text("live") {
                break;
            }
            shown.push(next);
        }
        assert_eq!(shown, turn);
        script.close(&mut link, false).await;
    }
    let mut script = Script::new().await;
    let first = script.open().await;
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let connection = script.connection(8).await;
    let opening = tokio::spawn(async move { client::open(connection).await });
    let request = script.describe().await;
    for item in [
        AgentEvent::turn_started(2),
        text("completed before refusal"),
        end(),
        AgentEvent::refused(request, "CANARY-INTERNAL-DESCRIBE"),
    ] {
        script.events.send(item).await.unwrap();
    }
    let failed = tokio::time::timeout(WAIT, opening).await.unwrap().unwrap();
    let error = match failed {
        Err(error) => error,
        Ok(_) => panic!("a rejected description opened a window"),
    };
    assert!(!format!("{error:?} {error}").contains("CANARY"));
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let (opening, _) = reopening(&script).await;
    let request = script.describe().await;
    script
        .snapshot(request, SessionView::default(), vec![])
        .await;
    let mut link = opening.await.unwrap();
    script
        .events
        .send(text("after recovered description"))
        .await
        .unwrap();
    assert_eq!(event(&mut link).await, text("after recovered description"));
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn the_same_link_serves_an_admitted_non_socket_stream() {
    let (window, host) = tokio::io::duplex(4096);
    let mut host = Raw(BufReader::new(host));
    let welcome: ToClient =
        serde_json::from_str(&support::fixture_text("link_welcome.json")).unwrap();
    host.send(&welcome).await;
    let mut connection = client::handshake(window, 7, false).await.unwrap();
    assert!(matches!(host.next::<ToHost>().await, ToHost::Hello { .. }));
    for frame in [ToClient::Restarting, ToClient::Ended { saved: true }] {
        let encoded = wisp_protocol::jsonl::line(&frame).unwrap();
        let (first, rest) = encoded.as_bytes().split_at(encoded.len() / 2);
        host.0.write_all(first).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), connection.next())
                .await
                .is_err()
        );
        host.0.write_all(rest).await.unwrap();
        assert_eq!(
            tokio::time::timeout(WAIT, connection.next())
                .await
                .unwrap()
                .unwrap(),
            frame
        );
    }
    drop(connection);
    let mut script = Script::new().await;
    let (window, host) = tokio::io::duplex(64);
    tokio::spawn(wispd::serve(host, script.handle.clone()));
    let connection = client::handshake(window, 7, false).await.unwrap();
    let mut link = client::open(connection).await.unwrap();
    for n in 0..client::READ_AHEAD {
        script.events.send(text(&n.to_string())).await.unwrap();
    }
    tokio::time::timeout(WAIT, async {
        while link.channels.events.len() < client::READ_AHEAD {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for n in 0..client::READ_AHEAD {
        assert_eq!(event(&mut link).await, text(&n.to_string()));
    }
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn each_agent_keeps_only_events_after_its_own_turn_end() {
    let mut script = Script::new().await;
    let mut first = script.open().await;
    let child = |event| AgentEvent::Agent {
        agent: wisp_protocol::AgentPath::new("/worker"),
        event: Box::new(event),
    };
    for expected in [
        AgentEvent::turn_started(2),
        text("main completed"),
        child(AgentEvent::turn_started(1)),
        child(text("child in flight")),
        end(),
    ] {
        script.events.send(expected.clone()).await.unwrap();
        assert_eq!(event(&mut first).await, expected);
    }
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    let (opening, _) = reopening(&script).await;
    let request = script.describe().await;
    script
        .snapshot(
            request,
            SessionView {
                events: vec![AgentEvent::turn_started(2), end()],
                ..Default::default()
            },
            vec![],
        )
        .await;
    let mut link = opening.await.unwrap();
    assert_eq!(event(&mut link).await, child(AgentEvent::turn_started(1)));
    assert_eq!(event(&mut link).await, child(text("child in flight")));
    script.close(&mut link, false).await;
}

#[tokio::test]
async fn an_unrequested_kernel_stop_is_not_reported_as_a_saved_end() {
    let mut script = Script::new().await;
    let mut link = script.open().await;
    let (unread, host) = tokio::io::duplex(1);
    let blocked = tokio::spawn(wispd::serve(host, script.handle.clone()));
    let mut raw = Raw(BufReader::new(unread));
    raw.send(&ToHost::Hello {
        contract: CONTRACT,
        build: 7,
        tail: false,
    })
    .await;
    raw.0.read_u8().await.unwrap();
    let error_file = link::error_file(&script.path);
    std::fs::write(&error_file, "start placeholder\n").unwrap();
    let (unused, _) = mpsc::channel(1);
    drop(std::mem::replace(&mut script.events, unused));
    let (requested, _) = tokio::time::timeout(WAIT, &mut script.ending)
        .await
        .unwrap()
        .unwrap();
    assert!(!requested);
    script.saved.take().unwrap().send(true).unwrap();
    tokio::time::timeout(WAIT, link.ended.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*link.ended.borrow(), Some(LinkEnd::Lost));
    assert!(error_file.exists());
    tokio::time::timeout(WAIT, blocked).await.unwrap().unwrap();
}

#[tokio::test]
async fn unchecked_preconnected_clients_cannot_replace_the_window() {
    let mut script = Script::new().await;
    let (first, host) = tokio::io::duplex(128);
    tokio::spawn(wispd::serve(host, script.handle.clone()));
    let first = client::handshake(first, 7, false).await.unwrap();
    let (second, host) = tokio::io::duplex(128);
    tokio::spawn(wispd::serve(host, script.handle.clone()));
    let second = client::handshake(second, 7, false).await.unwrap();
    let mut others = Vec::new();
    let commands: [fn(RequestId) -> ClientCommand; 3] = [
        |_| ClientCommand::queue("in-1", "unchecked"),
        |_| ClientCommand::Release,
        change,
    ];
    for command in commands {
        let (peer, host) = tokio::io::duplex(128);
        tokio::spawn(wispd::serve(host, script.handle.clone()));
        let mut peer = Raw(BufReader::new(peer));
        let welcome = hello(&mut peer).await;
        others.push((peer, command(welcome.first_request)));
    }
    assert!(!first.welcome.window && !second.welcome.window);
    let mut first = client::open(first).await.unwrap();
    assert!(
        tokio::time::timeout(WAIT, client::open(second))
            .await
            .unwrap()
            .is_err()
    );
    for (mut peer, command) in others {
        peer.send(&ToHost::Command(command)).await;
        let mut line = String::new();
        assert_eq!(
            tokio::time::timeout(WAIT, peer.0.read_line(&mut line))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    first
        .channels
        .commands
        .send(ClientCommand::CheckProcesses)
        .await
        .unwrap();
    assert_eq!(script.command().await, ClientCommand::CheckProcesses);
    assert!(script.handle.end(false).await);
    assert!(script.handle.end(true).await);
    script.finish(&mut first, true).await;
}

#[tokio::test]
async fn shutdown_waits_until_the_ended_frame_is_written() {
    for reads in [true, false] {
        let mut script = Script::new().await;
        let (window, host) = tokio::io::duplex(1);
        tokio::spawn(wispd::serve(host, script.handle.clone()));
        let mut raw = Raw(BufReader::new(window));
        raw.send(&ToHost::Hello {
            contract: CONTRACT,
            build: 7,
            tail: false,
        })
        .await;
        assert!(matches!(raw.next::<ToClient>().await, ToClient::Welcome(_)));
        raw.send(&ToHost::End { forced: false }).await;
        let (requested, forced) = tokio::time::timeout(WAIT, &mut script.ending)
            .await
            .unwrap()
            .unwrap();
        assert!(requested && !*forced.borrow());
        script.saved.take().unwrap().send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !script.host.is_finished(),
            "the host returned before Ended could fit in the pipe"
        );
        if reads {
            assert_eq!(
                raw.next::<ToClient>().await,
                ToClient::Ended { saved: true }
            );
        }
        assert!(
            tokio::time::timeout(WAIT, &mut script.host)
                .await
                .unwrap()
                .unwrap()
        );
    }
}

#[tokio::test]
async fn hello_is_answered_and_live_events_wait_while_an_opening_is_built() {
    let (opened, mut signal) = mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let waits = AtomicBool::new(true);
    let script = Script::with(SessionView::default(), 1, |session| {
        Host::new(session).with_outbound(move |frames, publish| {
            if matches!(frames.first(), Some(ToClient::Opened { .. }))
                && waits.swap(false, Ordering::SeqCst)
            {
                opened.send(()).unwrap();
                released.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            publish(frames);
        })
    })
    .await;
    let connection = script.connection(7).await;
    let opening = tokio::spawn(async move { client::open(connection).await.unwrap() });
    tokio::time::timeout(WAIT, signal.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(WAIT, client::connect(&script.path, 8, false))
        .await
        .unwrap()
        .unwrap();
    assert!(second.welcome.window);
    script.events.send(text("during")).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while script.events.capacity() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    let mut link = opening.await.unwrap();
    assert_eq!(event(&mut link).await, text("during"));
}

#[tokio::test]
async fn outbound_hook_wraps_opening_replay_and_live_batches_and_fails_closed() {
    let (seen, mut batches) = mpsc::unbounded_channel();
    let omitted = ToClient::event(text("omit"));
    let skip = omitted.clone();
    let mut script = Script::with(SessionView::default(), 1, |session| {
        Host::new(session).with_outbound(move |frames, publish| {
            for frame in &mut *frames {
                if let ToClient::Event(event) = frame
                    && let AgentEvent::TextDelta { text, .. } = event.as_mut()
                    && text == "live"
                {
                    *text = "projected".into();
                }
            }
            if !matches!(frames, [ToClient::Welcome(_)]) {
                seen.send(frames.to_vec()).unwrap();
            }
            let hidden = matches!(frames.first(), Some(ToClient::Opened { view, .. })
                if view.events.contains(&text("omit")));
            let hidden_page = matches!(frames, [ToClient::Event(event)] if matches!(&**event,
                AgentEvent::HistoryPage { view, .. } if view.events.contains(&text("omit"))));
            if frames != [skip.clone()] && !hidden && !hidden_page {
                publish(frames);
                publish(frames);
            }
        })
    })
    .await;
    let buffered = ToClient::event(text("pre-open"));
    let connection = script.buffer_before_open(text("pre-open")).await;
    let mut first = client::open(connection).await.unwrap();
    assert_eq!(event(&mut first).await, text("pre-open"));
    let batch = batches.try_recv().unwrap();
    assert!(matches!(&batch[..], [ToClient::Opened { now: None, .. }, e] if *e == buffered));
    drop(first);
    assert_eq!(script.command().await, ClientCommand::WindowGone);

    let (opening, _) = reopening(&script).await;
    let request = script.describe().await;
    let state = AgentEvent::AgentsSnapshot {
        request: None,
        agents: vec![],
    };
    script
        .snapshot(request, page_edge(4), vec![state.clone()])
        .await;
    let mut second = opening.await.unwrap();
    assert_eq!(event(&mut second).await, state);
    assert_eq!(event(&mut second).await, text("pre-open"));
    let batch = batches.try_recv().unwrap();
    assert!(
        matches!(&batch[..], [ToClient::Opened { now: Some(_), .. }, s, e]
        if *s == ToClient::event(state) && *e == buffered)
    );

    script.events.send(text("live")).await.unwrap();
    assert_eq!(event(&mut second).await, text("projected"));
    assert_eq!(
        batches.try_recv().unwrap(),
        [ToClient::event(text("projected"))]
    );
    second.channels.commands.send(ask(4, 9)).await.unwrap();
    let request = script.asked(4).await;
    script.page(request, Some(2), vec![]).await;
    let published = AgentEvent::HistoryPage {
        answers: RequestId(9),
        view: page_edge(2),
    };
    assert_eq!(event(&mut second).await, published);
    assert_eq!(batches.try_recv().unwrap(), [ToClient::event(published)]);
    second.channels.commands.send(ask(2, 9)).await.unwrap();
    let request = script.asked(2).await;
    script.page(request, None, vec![text("omit")]).await;
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    assert!(
        matches!(&batches.try_recv().unwrap()[..], [ToClient::Event(event)] if matches!(&**event,
        AgentEvent::HistoryPage { answers: RequestId(9), view } if view.events == [text("omit")]))
    );
    assert!(batches.try_recv().is_err());
    assert_eq!(
        tokio::time::timeout(WAIT, second.channels.events.recv())
            .await
            .unwrap(),
        None
    );
    assert_eq!(*second.ended.borrow(), Some(LinkEnd::Lost));

    let mut live = script.hello().await;
    live.send(&ToHost::OpenLive).await;
    assert_eq!(live.next::<ToClient>().await, ToClient::OpenedLive);
    assert_eq!(batches.try_recv().unwrap(), [ToClient::OpenedLive]);
    script.events.send(text("omit")).await.unwrap();
    assert_eq!(script.command().await, ClientCommand::WindowGone);
    assert_eq!(batches.try_recv().unwrap(), [omitted]);
    assert!(batches.try_recv().is_err());
    assert_eq!(
        tokio::time::timeout(WAIT, live.0.read_line(&mut String::new()))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    let connection = script.connection(8).await;
    let third = tokio::spawn(async move { client::open(connection).await });
    let request = script.describe().await;
    let view = SessionView {
        events: vec![text("omit")],
        ..Default::default()
    };
    script.snapshot(request, view, vec![]).await;
    assert!(third.await.unwrap().is_err());
    assert_eq!(script.command().await, ClientCommand::WindowGone);
}

async fn left(script: &mut Script) {
    assert_eq!(heard(script).await, ClientCommand::WindowGone);
    assert_eq!(script.command().await, ClientCommand::WindowGone);
}

async fn heard(script: &mut Script) -> ClientCommand {
    tokio::time::timeout(WAIT, script.window.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn the_chat_hears_when_a_window_opens_goes_or_is_taken_over() {
    let mut script = Script::new().await;
    assert_eq!(heard(&mut script).await, ClientCommand::WindowGone);
    let first = script.open().await;
    assert_eq!(heard(&mut script).await, ClientCommand::WindowOpened);
    drop(first);
    left(&mut script).await;
    let mut live = script.hello().await;
    live.send(&ToHost::OpenLive).await;
    assert_eq!(live.next::<ToClient>().await, ToClient::OpenedLive);
    live.send(&ToHost::Command(ClientCommand::Cancel)).await;
    assert_eq!(script.command().await, ClientCommand::Cancel);
    assert!(script.window.try_recv().is_err());
    drop(live);
    left(&mut script).await;
    let mut live = script.hello().await;
    live.send(&ToHost::OpenLive).await;
    assert_eq!(live.next::<ToClient>().await, ToClient::OpenedLive);
    let mut links = Vec::new();
    for index in 0..2 {
        let (opening, _) = reopening(&script).await;
        if index == 0 {
            assert_eq!(live.next::<ToClient>().await, ToClient::Taken);
            left(&mut script).await;
        }
        assert_eq!(heard(&mut script).await, ClientCommand::WindowOpened);
        let request = script.describe().await;
        script
            .snapshot(request, SessionView::default(), vec![])
            .await;
        links.push(opening.await.unwrap());
    }
    let mut taker = links.pop().unwrap();
    let mut taken = links.pop().unwrap();
    tokio::time::timeout(WAIT, taken.ended.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*taken.ended.borrow(), Some(LinkEnd::Taken));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), script.window.recv())
            .await
            .is_err()
    );
    for command in [ClientCommand::WindowOpened, ClientCommand::WindowGone] {
        taker.channels.commands.send(command).await.unwrap();
        assert!(matches!(
            event(&mut taker).await,
            AgentEvent::Rejected { .. }
        ));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), script.commands.recv())
            .await
            .is_err()
    );
    script.close(&mut taker, false).await;
}
