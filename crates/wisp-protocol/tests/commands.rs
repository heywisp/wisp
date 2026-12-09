#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixture helpers fail the test on any read, write or parse error"
)]

mod support;

use serde_json::json;
use support::golden;
use wisp_protocol::Pair;
use wisp_protocol::slot::{SlotSpan, SlotTone};
use wisp_protocol::{
    AgentEvent, ClientCommand, CommandLine, CommandOutcome, CommandRefusal, CommandWait, InputId,
    RejectKind, RequestId,
};

fn refused(kind: CommandRefusal, hint: &str) -> CommandOutcome {
    CommandOutcome::Refused {
        kind,
        hint: hint.into(),
    }
}

#[test]
fn plugin_commands_and_their_answers_match_their_fixtures() {
    golden(
        "command_run_plugin_command",
        &ClientCommand::RunPluginCommand {
            name: "acme:deploy".into(),
            args: wisp_protocol::Secret::new("staging --dry"),
            request: RequestId(7),
        },
    );
    let outcomes = [
        ("none", CommandOutcome::None),
        (
            "note",
            CommandOutcome::Note {
                text: "3 files tidied".into(),
            },
        ),
        (
            "lines",
            CommandOutcome::Lines {
                lines: vec![
                    CommandLine::Row {
                        left: vec![SlotSpan::Text {
                            text: "Skills".into(),
                            tone: SlotTone::Text,
                            bold: true,
                        }],
                        right: vec![SlotSpan::Text {
                            text: "1".into(),
                            tone: SlotTone::Text,
                            bold: false,
                        }],
                    },
                    CommandLine::Text {
                        spans: vec![SlotSpan::Text {
                            text: "  A project guide".into(),
                            tone: SlotTone::Muted,
                            bold: false,
                        }],
                    },
                ],
            },
        ),
        (
            "sent",
            CommandOutcome::Sent {
                input: InputId("wisp-command-2".into()),
            },
        ),
        (
            "failed",
            CommandOutcome::Failed {
                message: "the acme plugin panicked".into(),
            },
        ),
        ("timed_out", CommandOutcome::TimedOut),
        ("cancelled", CommandOutcome::Cancelled),
        (
            "refused_unknown",
            refused(CommandRefusal::Unknown, "there is no command /acme:nope"),
        ),
        (
            "refused_busy",
            refused(CommandRefusal::Busy, "Deploy runs between turns."),
        ),
        (
            "refused_plugin_off",
            refused(CommandRefusal::PluginOff, "the acme plugin is turned off"),
        ),
        (
            "refused_too_many",
            refused(
                CommandRefusal::TooMany,
                "32 messages are already waiting. Send this after the turn.",
            ),
        ),
        (
            "refused_empty",
            refused(CommandRefusal::Empty, "empty message: nothing to send"),
        ),
    ];
    for (name, outcome) in outcomes {
        golden(
            &format!("event_command_done_{name}"),
            &AgentEvent::CommandDone {
                args_safe_to_echo: false,
                answers: RequestId(7),
                outcome,
            },
        );
    }
    for (name, until) in [
        ("call", CommandWait::Call),
        ("hook", CommandWait::Hook),
        ("command", CommandWait::Command),
    ] {
        golden(
            &format!("event_command_deferred_{name}"),
            &AgentEvent::CommandDeferred {
                request: RequestId(8),
                until,
            },
        );
    }
}

#[test]
fn a_command_with_no_args_reads_as_empty() {
    let command: ClientCommand = serde_json::from_value(json!({
        "type": "run_plugin_command",
        "name": "acme:deploy",
        "request": 1,
    }))
    .unwrap();
    assert_eq!(
        command,
        ClientCommand::RunPluginCommand {
            name: "acme:deploy".into(),
            args: wisp_protocol::Secret::new(String::new()),
            request: RequestId(1),
        }
    );
}

#[test]
fn newer_outcomes_waits_and_refusals_read_as_their_catch_alls() {
    let outcome: CommandOutcome = serde_json::from_value(json!({"type": "sulked"})).unwrap();
    assert_eq!(outcome, CommandOutcome::Unknown);
    let line: CommandLine = serde_json::from_value(json!({"type": "new_line"})).unwrap();
    assert_eq!(line, CommandLine::Unknown);
    let until: CommandWait = serde_json::from_value(json!("the_moon")).unwrap();
    assert_eq!(until, CommandWait::Unknown);
    let refusal: CommandOutcome =
        serde_json::from_value(json!({"type": "refused", "kind": "too_tired", "hint": "later"}))
            .unwrap();
    assert_eq!(refusal, refused(CommandRefusal::Other, "later"));
    let unknown: CommandRefusal = serde_json::from_value(json!("unknown")).unwrap();
    assert_eq!(unknown, CommandRefusal::Unknown);
}

#[test]
fn session_descriptions_and_window_loss_match_their_fixtures() {
    golden(
        "command_describe_session",
        &ClientCommand::DescribeSession {
            request: RequestId(9),
            tail: false,
        },
    );
    golden(
        "command_describe_earlier",
        &ClientCommand::DescribeEarlier {
            request: RequestId(9),
            before: 12,
        },
    );
    golden(
        "event_history_page",
        &AgentEvent::HistoryPage {
            answers: RequestId(9),
            view: wisp_protocol::SessionView {
                events: vec![AgentEvent::retry_started(12, 11, None)],
                retried_on: [(
                    12,
                    Pair {
                        endpoint: "work".into(),
                        model: "example-model".into(),
                        effort: wisp_protocol::Effort::Low,
                    },
                )]
                .into(),
                earlier: Some(11),
                pages: true,
                ..Default::default()
            },
        },
    );
    golden("command_window_gone", &ClientCommand::WindowGone);
    golden("command_window_opened", &ClientCommand::WindowOpened);
    golden(
        "command_returned_taken",
        &ClientCommand::ReturnedTaken {
            ids: vec![InputId("tui-7".into())],
        },
    );
    golden(
        "event_session_snapshot",
        &AgentEvent::SessionSnapshot {
            answers: RequestId(9),
            view: wisp_protocol::SessionView {
                returned: vec![wisp_protocol::Returned {
                    id: Some(InputId("tui-7".into())),
                    text: "later".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            now: wisp_protocol::Now {
                endpoint: "work".into(),
                model: "model".into(),
                effort: wisp_protocol::Effort::Low,
                cache_ttl: wisp_protocol::CacheTtl::OneHour,
                next: Some(wisp_protocol::NextTurn {
                    model: Some("next".into()),
                    ..Default::default()
                }),
                endpoints: Vec::new(),
            },
            state: vec![AgentEvent::AgentsSnapshot {
                request: None,
                agents: Vec::new(),
            }],
        },
    );
    let old = r#"{"text":"later","images":[],"missing":0}"#;
    let returned: wisp_protocol::Returned = serde_json::from_str(old).unwrap();
    assert_eq!(returned.id, None);
    assert_eq!(serde_json::to_string(&returned).unwrap(), old);
}

#[test]
fn a_tail_request_is_additive_to_the_permanent_link() {
    use wisp_protocol::link::{ToClient, ToHost};
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum Legacy {
        Hello { contract: u32, build: u64 },
        Opened { view: LegacyView },
    }
    #[derive(serde::Deserialize)]
    struct LegacyView {
        earlier: Option<u64>,
    }
    let old = include_str!("fixtures/link_hello.json");
    assert_eq!(
        wisp_protocol::link::read::<ToHost>(old),
        Some(ToHost::Hello {
            contract: 1,
            build: 7,
            tail: false
        })
    );
    let hello = ToHost::Hello {
        contract: 1,
        build: 7,
        tail: true,
    };
    let wire = wisp_protocol::jsonl::line(&hello).unwrap();
    assert!(wire.contains(r#""tail":true"#));
    assert_eq!(wisp_protocol::link::read(&wire), Some(hello));
    assert!(matches!(
        wisp_protocol::link::read(&wire),
        Some(Legacy::Hello {
            contract: 1,
            build: 7
        })
    ));
    let opening: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/opening.json")).unwrap();
    let view = serde_json::json!({"events": [], "returned": [], "input_ids": [], "started": null, "retried_on": {}});
    let mut old_opened =
        serde_json::json!({"type": "opened", "data": {"opening": opening, "view": view}});
    assert!(
        matches!(wisp_protocol::link::read(&old_opened.to_string()), Some(ToClient::Opened { view, .. }) if view.earlier.is_none())
    );
    old_opened["data"]["view"]["earlier"] = json!(12);
    let ToClient::Opened {
        opening,
        mut view,
        now,
    } = wisp_protocol::link::read(&old_opened.to_string()).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(view.earlier, Some(12));
    assert_eq!(view.page_cursor(), None);
    view.pages = true;
    assert_eq!(view.page_cursor(), Some(12));
    let wire = wisp_protocol::jsonl::line(&ToClient::Opened {
        opening,
        now,
        view: view.clone(),
    })
    .unwrap();
    assert!(wire.starts_with(r#"{"type":"opened""#));
    assert!(matches!(
        wisp_protocol::link::read(&wire),
        Some(Legacy::Opened {
            view: LegacyView { earlier: Some(12) }
        })
    ));
    view.earlier = None;
    assert_eq!(view.page_cursor(), None);
}

#[test]
fn the_permanent_link_and_daemon_frames_match_their_fixtures() {
    use wisp_protocol::link::{Exe, FromDaemon, ToClient, ToDaemon, ToHost, Welcome};

    golden(
        "link_hello",
        &ToHost::Hello {
            contract: 1,
            build: 7,
            tail: false,
        },
    );
    golden("link_open", &ToHost::Open);
    golden("link_open_live", &ToHost::OpenLive);
    golden("link_opened_live", &ToClient::OpenedLive);
    golden("link_window_open", &ToClient::WindowOpen);
    golden("link_end", &ToHost::End { forced: false });
    golden("link_restart", &ToHost::Restart { wait: true });
    golden("link_restarting", &ToClient::Restarting);
    golden("link_exe", &ToHost::Exe);
    golden(
        "link_exe_report",
        &ToClient::Exe(Exe {
            pid: 4242,
            inode: 1835092,
            sha256: "ab".repeat(32),
            path: "/placeholder/wisp".into(),
        }),
    );
    golden(
        "link_receipt",
        &ToClient::Receipt {
            id: Some(InputId("in-1".into())),
            request: None,
            selection: None,
            refused: None,
        },
    );
    golden(
        "link_receipt_refused",
        &ToClient::Receipt {
            id: Some(InputId("in-2".into())),
            request: None,
            selection: None,
            refused: Some(RejectKind::TooMany),
        },
    );
    golden(
        "link_receipt_request",
        &ToClient::Receipt {
            id: None,
            request: Some(RequestId(4294967296)),
            selection: Some(Pair {
                endpoint: "direct".into(),
                model: "claude-sonnet-5-5".into(),
                effort: wisp_protocol::Effort::High,
            }),
            refused: None,
        },
    );
    golden(
        "link_receipt_request_refused",
        &ToClient::Receipt {
            id: None,
            request: Some(RequestId(4294967297)),
            selection: None,
            refused: Some(RejectKind::Other("settings".into())),
        },
    );
    golden(
        "link_receipt_queued",
        &ToClient::Receipt {
            id: None,
            request: None,
            selection: None,
            refused: None,
        },
    );
    golden(
        "link_welcome",
        &ToClient::Welcome(Welcome {
            contract: 1,
            build: 7,
            wisp: "0.1.0".into(),
            session: "abcd-1234".into(),
            first_request: RequestId(1),
            folder: "/project".into(),
            window: false,
            restart: true,
        }),
    );
    golden(
        "link_refused",
        &ToClient::Refused {
            contract: 1,
            wisp: "0.1.0".into(),
        },
    );
    golden("daemon_hello", &ToDaemon::Hello { daemon: 1 });
    golden("daemon_welcome", &FromDaemon::Welcome { daemon: 1 });
    golden("daemon_refused", &FromDaemon::Refused { daemon: 1 });
    golden("daemon_stop", &ToDaemon::Stop);
}

#[test]
fn a_running_chat_row_keeps_its_hosted_fact() {
    let row = wisp_protocol::ChatRow {
        id: "abcd-1234".into(),
        name: Some("A kept chat".into()),
        topic: String::new(),
        typed: String::new(),
        active_at: "1h ago".into(),
        account: None,
        mark: None,
        model: None,
        agents: 0,
        open_elsewhere: true,
        hosted: true,
    };
    golden(
        "event_hosted_chat",
        &AgentEvent::ChatsListed {
            request: RequestId(1),
            chats: vec![row],
        },
    );
}

#[test]
fn spend_listing_and_its_answer_match_their_fixtures() {
    use wisp_protocol::{AccountSpend, SpendDay, SpendWindow};

    golden(
        "command_list_spend",
        &ClientCommand::ListSpend {
            request: RequestId(2),
        },
    );
    let total = AccountSpend {
        usd: 3.0,
        plan_usd: Some(1.0),
        lower_bound: true,
    };
    let accounts: std::collections::BTreeMap<_, _> = [
        ("api".into(), AccountSpend::charged(None, Some(2.0), true)),
        (
            "subscription".into(),
            AccountSpend {
                usd: 1.0,
                plan_usd: Some(1.0),
                lower_bound: true,
            },
        ),
    ]
    .into();
    golden(
        "event_spend_listed",
        &AgentEvent::SpendListed {
            request: RequestId(2),
            days: vec![SpendDay {
                day: "2026-11-14".into(),
                accounts: accounts.clone(),
                total,
            }],
            window: SpendWindow {
                since: Some("2026-11-14".into()),
                accounts,
                total,
            },
        },
    );
}

#[test]
fn private_plugin_arguments_keep_the_wire_string_but_never_appear_in_debug() {
    let args = "sign-in linear http://127.0.0.1:8123/oauth-callback?code=CANARY-code-0011&state=CANARY-state";
    let json = json!({"type":"run_plugin_command", "name":"mcp:mcp", "args":args, "request":7});
    let command: ClientCommand = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&command).unwrap(), json);
    assert!(!format!("{command:?}").contains("CANARY"));
    let ClientCommand::RunPluginCommand { args: received, .. } = command else {
        panic!("not a plugin command")
    };
    assert_eq!(received.expose(), args);
}

#[test]
fn restart_readiness_matches_its_fixtures() {
    use wisp_protocol::{AgentPath, RestartState, Unfinished, Unready};

    golden("command_get_ready", &ClientCommand::GetReady { on: true });
    for (name, state, open) in [
        (
            "getting_ready",
            RestartState::GettingReady,
            vec![Unready {
                agent: AgentPath::root(),
                what: Unfinished::Reply,
                title: None,
                target: String::new(),
                running_ms: 1250,
                opening: true,
            }],
        ),
        ("ready", RestartState::Ready, Vec::new()),
        ("cancelled", RestartState::Cancelled, Vec::new()),
    ] {
        golden(
            &format!("event_restart_{name}"),
            &AgentEvent::Restart { state, open },
        );
    }
    golden("event_ready_to_restart", &AgentEvent::ReadyToRestart);
    let row: Unready = serde_json::from_value(json!({
        "agent": "/", "what": "future_kind", "target": "", "running_ms": 0
    }))
    .unwrap();
    assert_eq!(row.what, Unfinished::Other);
    assert_eq!(
        serde_json::to_value(&row).unwrap(),
        json!({
            "agent": "/", "what": "other", "target": "", "running_ms": 0
        })
    );
    let mut rows = vec![row.clone(), row];
    rows[0].running_ms = 1250;
    rows[1].running_ms = u64::MAX - 1;
    wisp_protocol::age_unready(&mut rows, std::time::Duration::from_micros(2501));
    assert_eq!(rows[0].running_ms, 1252);
    assert_eq!(rows[1].running_ms, u64::MAX);
    wisp_protocol::age_unready(&mut rows, std::time::Duration::MAX);
    assert!(rows.iter().all(|row| row.running_ms == u64::MAX));
}

#[test]
fn command_done_requires_explicit_permission_to_echo_args() {
    let old = include_str!("fixtures/event_command_done_none.json");
    let decoded: AgentEvent = serde_json::from_str(old).unwrap();
    assert!(matches!(
        decoded,
        AgentEvent::CommandDone {
            args_safe_to_echo: false,
            ..
        }
    ));
    let mut wire = serde_json::to_value(decoded).unwrap();
    assert!(wire.get("args_safe_to_echo").is_none());
    wire["args_safe_to_echo"] = json!(true);
    assert!(matches!(
        serde_json::from_value::<AgentEvent>(wire).unwrap(),
        AgentEvent::CommandDone {
            args_safe_to_echo: true,
            ..
        }
    ));
}
