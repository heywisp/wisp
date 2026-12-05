use std::convert::identity;

use wisp_protocol::settings::{
    AppliedChange, Consequence, Layer, SettingChange, SettingTarget, SettingValue, SwitchTarget,
    Withdrawal, site_path,
};
use wisp_protocol::{CacheTtl, Effort, MessageTime, SessionConfig};

use crate::agent::testing::flag;
use crate::agent::tool_tests::settings_queue::Host;
use crate::clock::StillClock;
use crate::resume::LoggedSession;
use crate::settings::host::StartLayers;
use crate::test_guard::records;

use super::background::extends;

use super::marker::{assert_rebuilds, change, other_without_native};
use super::quote::{describe, withdrawal};
use super::resume_bytes::last_message_lines;
use super::*;

const SONNET: &str = "claude-sonnet-4-6";

fn settled(event: &AgentEvent, request: u64) -> bool {
    matches!(
        event,
        AgentEvent::SettingsChanged { answers: Some(RequestId(r)), .. } if *r == request
    ) || answers(event, request)
}

async fn ask(live: &mut Live, request: u64, changes: Vec<SettingChange>) -> AgentEvent {
    live.send(ClientCommand::ChangeSettings {
        request: RequestId(request),
        changes,
        save: false,
    })
    .await;
    live.until(|e| settled(e, request)).await
}

fn hanging() -> Arc<Fake> {
    hanging_with_cancellations(1)
}

fn hanging_with_cancellations(cancellations: usize) -> Arc<Fake> {
    scripted(
        [
            answer("Hello.", 1_000),
            compaction(SUMMARY),
            answer("Second.", 300),
        ]
        .into_iter()
        .chain((0..cancellations).map(|_| Step::hang()))
        .chain([answer("Fourth.", 400)])
        .collect(),
    )
}

fn on_sonnet(store: &MemoryStore, provider: &Arc<Fake>, config: &str) -> Agent {
    let session = SessionConfig {
        model: SONNET.to_owned(),
        ..default_session()
    };
    let agent = Agent::new(provider.clone(), session).with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    two_endpoints(agent, provider.clone()).with_model_settings(models(config))
}

async fn compacted_with_a_turn(live: &mut Live) {
    live.turn("u1", "first").await;
    live.compact(2, None).await;
    assert!(completed(&live.turn("u2", "second").await));
}

async fn start_switch(live: &mut Live, id: &str, message: &str) {
    live.send(send(id, message)).await;
    live.until(|e| {
        matches!(
            e,
            AgentEvent::CompactionStarted {
                trigger: CompactionTrigger::Switch,
                ..
            }
        )
    })
    .await;
}

async fn cancel_switch(live: &mut Live) -> AgentEvent {
    live.send(ClientCommand::Cancel).await;
    live.until(|e| matches!(e, AgentEvent::TurnEnded { .. }))
        .await;
    live.until(|e| withdrawal(std::slice::from_ref(e)).is_some())
        .await
}

fn named(changes: &[AppliedChange]) -> Vec<(&'static str, Option<SettingValue>)> {
    changes
        .iter()
        .map(|c| (c.target.spec().name, c.value.clone()))
        .collect()
}

fn text(value: &str) -> Option<SettingValue> {
    Some(SettingValue::Text(value.to_owned()))
}

fn logged_withdrawal(store: &MemoryStore) -> LogEvent {
    log_events(store)
        .into_iter()
        .rfind(|e| {
            matches!(
                e,
                LogEvent::SettingsChanged {
                    withdrawn: Some(_),
                    ..
                }
            )
        })
        .unwrap()
}

#[tokio::test]
async fn a_withdrawal_puts_back_an_effort_the_old_model_cant_take_and_restates_the_pair() {
    let store = MemoryStore::default();
    let provider = hanging();
    let config = "[endpoints.env.models.\"claude-opus-5-5\"]\nnative_compaction = false\n";
    let mut live = Live::start(on_sonnet(&store, &provider, config));
    compacted_with_a_turn(&mut live).await;
    change_model(&mut live, 3, "claude-opus-5-5", Some(Effort::Xhigh)).await;
    start_switch(&mut live, "u3", "third").await;
    let withdrawn = cancel_switch(&mut live).await;
    let snapshot = describe_rows(&mut live, 4).await;
    let (agent, _) = live.close().await;
    let AgentEvent::SettingsChanged {
        model,
        effort,
        cache,
        changes,
        withdrawn: Some(Withdrawal::SwitchCompactionCancelled),
        restored: Some(restored),
        ..
    } = &withdrawn
    else {
        panic!("{withdrawn:?}");
    };
    assert_eq!(model, SONNET);
    assert_eq!(*effort, Effort::Medium);
    assert_eq!(restored.effort, Effort::Medium);
    assert_eq!(*cache, CacheEffect::Kept);
    assert_eq!(
        named(changes),
        [
            ("model", text(SONNET)),
            ("endpoint", text("env")),
            ("effort", text("medium")),
        ]
    );
    assert!(
        changes
            .iter()
            .all(|c| c.layer == crate::settings::Layer::Session.wire())
    );
    assert!(agent.pending_settings().is_none());
    assert!(snapshot.contains(&("model", text(SONNET))), "{snapshot:?}");
    assert!(
        snapshot.contains(&("effort", text("medium"))),
        "{snapshot:?}"
    );
    assert_rebuilds(&store, &agent);
    let mut agent = Agent::new(
        scripted(Vec::new()),
        SessionConfig {
            model: "gemini-4-carbon-high".into(),
            effort: Effort::High,
            ..default_session()
        },
    );
    agent.restate_session("effort", SettingValue::Text("low".into()));
    agent.settings.pending = Some(crate::agent::settings::Pending {
        endpoint: agent.endpoint,
        model: SONNET.into(),
        effort: Effort::Low,
    });
    let (events, mut received) = mpsc::channel(32);
    agent
        .withdraw_switch(Withdrawal::SwitchCompactionCancelled, &events)
        .await;
    assert_eq!(agent.session.effort, Effort::High);
    assert!(agent.pending_settings().is_none());
    assert!(matches!(
        received.recv().await,
        Some(AgentEvent::SettingsChanged {
            effort: Effort::High,
            cache: CacheEffect::Kept,
            changes,
            ..
        }) if named(&changes).contains(&("effort", text("high")))
    ));
}

async fn change_model(live: &mut Live, request: u64, model: &str, effort: Option<Effort>) {
    live.send(ClientCommand::shortcut(
        RequestId(request),
        None,
        Some(model.to_owned()),
        effort,
    ))
    .await;
    live.until(|e| settled(e, request)).await;
}

async fn describe_rows(live: &mut Live, request: u64) -> Vec<(&'static str, Option<SettingValue>)> {
    live.send(ClientCommand::DescribeSettings {
        request: RequestId(request),
    })
    .await;
    let answer = live
        .until(|e| matches!(e, AgentEvent::SettingsSnapshot(s) if s.answers == RequestId(request)))
        .await;
    let AgentEvent::SettingsSnapshot(snapshot) = answer else {
        unreachable!()
    };
    snapshot
        .settings
        .iter()
        .filter(|row| row.layer == crate::settings::Layer::Session.wire())
        .map(|row| (row.name.spec().name, row.value.clone()))
        .collect()
}

#[tokio::test]
async fn a_withdrawal_keeps_a_pending_effort_the_old_model_takes_and_reports_its_rebuild() {
    let store = MemoryStore::default();
    let provider = hanging();
    let config = "[endpoints.other.models.\"claude-sonnet-4-6\"]\nnative_compaction = false\n";
    let mut live = Live::start(on_sonnet(&store, &provider, config));
    compacted_with_a_turn(&mut live).await;
    change(&mut live, 3, Some("other"), Some(Effort::Low)).await;
    start_switch(&mut live, "u3", "third").await;
    let withdrawn = cancel_switch(&mut live).await;
    assert!(completed(&live.turn("u4", "fourth").await));
    let (agent, _) = live.close().await;
    let AgentEvent::SettingsChanged {
        endpoint,
        effort,
        cache,
        changes,
        restored: Some(restored),
        ..
    } = &withdrawn
    else {
        panic!("{withdrawn:?}");
    };
    assert_eq!(endpoint, "env");
    assert_eq!(*effort, Effort::Low);
    assert_eq!(restored.effort, Effort::Medium);
    assert_eq!(
        *cache,
        CacheEffect::Rebuilt {
            reason: RebuildReason::EffortChange
        }
    );
    assert_eq!(
        named(changes),
        [("model", text(SONNET)), ("endpoint", text("env"))]
    );
    assert_eq!(agent.session.effort, Effort::Low);
    assert_eq!(agent.endpoint_name(), "env");
    assert_rebuilds(&store, &agent);
}

fn pending_auto_compact(agent: &Agent) -> Option<bool> {
    let next = agent.next_auto_compact();
    (next != agent.auto_compact()).then_some(next)
}

#[tokio::test]
async fn a_withdrawal_carries_every_pending_request_option() {
    let store = MemoryStore::default();
    let provider = hanging();
    let agent = other_without_native(&store, &provider).with_clock(Arc::new(StillClock));
    let options = agent.request_options();
    let set = |name: &str, value: SettingValue| SettingChange::named(name, value).unwrap();
    let mut live = Live::start(agent);
    ask(
        &mut live,
        1,
        vec![set("context.auto_compact", SettingValue::Bool(false))],
    )
    .await;
    compacted_with_a_turn(&mut live).await;
    change(&mut live, 3, Some("other"), None).await;
    ask(
        &mut live,
        4,
        vec![
            set("cache_ttl", SettingValue::Text("5m".into())),
            set("debug_cache", SettingValue::Bool(!options.debug_cache)),
            set("time", SettingValue::Text("off".into())),
            set("context.context_note", SettingValue::Bool(false)),
            set("context.auto_compact", SettingValue::Bool(true)),
            set(
                "refusal_fallback",
                SettingValue::Bool(!options.refusal_fallback),
            ),
        ],
    )
    .await;
    start_switch(&mut live, "u3", "third").await;
    let withdrawn = cancel_switch(&mut live).await;
    let (agent, _) = live.close().await;
    let AgentEvent::SettingsChanged {
        cache,
        changes,
        restored: Some(restored),
        ..
    } = &withdrawn
    else {
        panic!("{withdrawn:?}");
    };
    assert_eq!(
        *cache,
        CacheEffect::Rebuilt {
            reason: RebuildReason::RequestOptionChange
        }
    );
    assert_eq!(restored.cache_ttl, wisp_protocol::CacheTtl::OneHour);
    let expected = [
        ("model", text("claude-opus-5-5")),
        ("endpoint", text("env")),
        ("cache_ttl", text("5m")),
        (
            "debug_cache",
            Some(SettingValue::Bool(!options.debug_cache)),
        ),
        (
            "refusal_fallback",
            Some(SettingValue::Bool(!options.refusal_fallback)),
        ),
        ("time", text("off")),
        ("context.context_note", Some(SettingValue::Bool(false))),
        ("context.auto_compact", Some(SettingValue::Bool(true))),
    ];
    assert_eq!(named(changes), expected);
    assert_eq!(changes[2].cache, Some(CacheEffect::Kept));
    assert_eq!(
        changes[2].next_cache_ttl,
        Some(wisp_protocol::CacheTtl::FiveMinutes)
    );
    assert_eq!(changes[4].cache, Some(CacheEffect::Kept));
    assert_eq!(changes[4].layer, Layer::Session);
    let LogEvent::SettingsChanged {
        changes: logged,
        cache: logged_cache,
        ..
    } = logged_withdrawal(&store)
    else {
        unreachable!()
    };
    assert_eq!(&logged_cache, cache);
    assert_eq!(logged[4].layer, Layer::Session);
    let logged: Vec<_> = logged
        .iter()
        .map(|c| (c.target.known().unwrap().spec().name, c.value.clone()))
        .collect();
    assert_eq!(logged, expected);
    assert_rebuilds(&store, &agent);
    let option_state = |agent: &Agent| {
        (
            (
                agent.session.message_time,
                agent.session.context_note,
                Some(agent.auto_compact()),
            ),
            (
                agent.next_message_time(),
                agent.next_context_note(),
                pending_auto_compact(agent),
            ),
        )
    };
    let live_options = option_state(&agent);
    assert_eq!(
        live_options,
        (
            (MessageTime::Local, true, Some(false)),
            (Some(MessageTime::Off), Some(false), Some(true))
        ),
        "live current and pending (time, context note, auto compact)"
    );
    let folded_options = |folded: &LoggedSession| {
        (
            (
                folded.current.message_time,
                folded.current.context_note,
                folded.current.auto_compact,
            ),
            (
                folded.later.time,
                folded.later.context_note,
                folded.later.auto_compact,
            ),
        )
    };
    let folded = folded_options(&LoggedSession::read(&records(&store)).unwrap());
    let (_, resumed) = resume_withdrawal(&store, &provider, identity);
    assert_eq!(
        (folded, option_state(&resumed)),
        (live_options, live_options),
        "folded and resumed current and pending (time, context note, auto compact)"
    );
    let mut live = Live::start(resumed);
    assert!(completed(&live.turn("u4", "fourth").await));
    let (agent, _) = live.close().await;
    assert_eq!(
        option_state(&agent),
        ((MessageTime::Off, false, Some(true)), (None, None, None)),
        "the next ordinary turn applied the pending options"
    );
    let before = provider.body(2);
    let after = provider.body(4);
    extends(&provider, 2, 4);
    assert_eq!(before["fallbacks"].is_string(), options.refusal_fallback);
    assert_eq!(after["fallbacks"].is_string(), !options.refusal_fallback);

    let mut legacy = records(&store);
    for record in &mut legacy {
        if let LogEvent::SettingsChanged {
            changes,
            withdrawn: Some(_),
            ..
        } = &mut record.event
        {
            changes.retain(|c| {
                matches!(
                    c.target.known().unwrap().spec().name,
                    "model" | "endpoint" | "cache_ttl" | "debug_cache"
                )
            });
        }
    }
    let legacy = LoggedSession::read(&legacy).unwrap();
    assert_eq!(legacy.later.cache_ttl, Some(CacheTtl::FiveMinutes));
    assert_eq!(legacy.later.debug_cache, Some(!options.debug_cache));
    assert_eq!(legacy.later.refusal_fallback, None);
    assert_eq!(
        folded_options(&legacy),
        live_options,
        "cache-only withdrawal"
    );
}

fn resume_withdrawal(
    store: &MemoryStore,
    provider: &Arc<Fake>,
    configure: impl FnOnce(Agent) -> Agent,
) -> (MemoryStore, Agent) {
    let records = records(store);
    let (store, log) = continued(&records);
    let agent = configure(other_without_native(&store, provider).with_clock(Arc::new(StillClock)))
        .with_log(log, log_context())
        .resume(&records, 0)
        .unwrap();
    (store, agent)
}

fn assert_withdrawn_time(store: &MemoryStore, layer: Layer, session_time: Option<&str>) {
    let LogEvent::SettingsChanged { changes, .. } = logged_withdrawal(store) else {
        unreachable!()
    };
    let time = changes
        .iter()
        .find(|c| c.target.known().unwrap().spec().name == "time")
        .unwrap();
    assert_eq!(time.layer, layer);
    assert_eq!(time.value, text("off"));

    let folded = LoggedSession::read(&records(store)).unwrap();
    assert_eq!(
        folded
            .session_values
            .iter()
            .find(|v| v.target.spec().name == "time")
            .and_then(|v| v.value.clone()),
        session_time.and_then(text),
    );
}

async fn check_withdrawn_time(layer: Layer) {
    let store = MemoryStore::default();
    let from_flag = layer == Layer::Flag;
    let provider = hanging_with_cancellations(if from_flag { 2 } else { 1 });
    let agent = other_without_native(&store, &provider).with_clock(Arc::new(StillClock));
    let mut live = Live::start(agent);
    if from_flag {
        ask(
            &mut live,
            1,
            vec![SettingChange::named("time", SettingValue::Text("utc".into())).unwrap()],
        )
        .await;
    }
    compacted_with_a_turn(&mut live).await;
    live.close().await;

    let (store, agent) = resume_withdrawal(&store, &provider, |agent| {
        agent.with_start_layers(StartLayers {
            flags: from_flag.then(|| flag("time", "off")).into_iter().collect(),
            ..Default::default()
        })
    });
    let host = Host::new(false);
    host.open();
    let mut live = Live::start(agent.with_settings_host(host));
    change(&mut live, 3, Some("other"), None).await;
    if layer == Layer::Config {
        live.send(ClientCommand::ChangeSettings {
            request: RequestId(4),
            changes: [
                ("time", text("off")),
                ("context.auto_compact", Some(SettingValue::Bool(false))),
            ]
            .into_iter()
            .map(|(path, value)| SettingChange {
                target: SettingTarget::Path(site_path(path).unwrap()),
                value,
            })
            .collect(),
            save: true,
        })
        .await;
        assert!(matches!(
            live.until(|e| settled(e, 4)).await,
            AgentEvent::SettingsChanged { .. }
        ));
    }
    start_switch(&mut live, "u3", "third").await;
    cancel_switch(&mut live).await;
    let (cancelled, _) = live.close().await;
    assert_withdrawn_time(&store, layer, from_flag.then_some("utc"));

    let resumed = if from_flag {
        let (store, agent) = resume_withdrawal(&store, &provider, identity);
        let mut live = Live::start(agent);
        change(&mut live, 5, Some("other"), None).await;
        start_switch(&mut live, "u4", "fourth").await;
        cancel_switch(&mut live).await;
        live.close().await;
        assert_withdrawn_time(&store, Layer::Default, Some("utc"));
        resume_withdrawal(&store, &provider, identity).1
    } else {
        let auto_compact =
            |agent: &Agent| (Some(agent.auto_compact()), pending_auto_compact(agent));
        let live_options = auto_compact(&cancelled);
        assert_eq!(live_options, (Some(true), Some(false)));
        let folded = LoggedSession::read(&records(&store)).unwrap();
        let (_, resumed) =
            resume_withdrawal(&store, &provider, |agent| agent.with_auto_compact(false));
        assert_eq!(
            (
                (folded.current.auto_compact, folded.later.auto_compact),
                auto_compact(&resumed)
            ),
            (live_options, live_options),
            "first saved auto-compact edit, folded and resumed (current, pending)"
        );
        resumed
    };
    let mut live = Live::start(resumed);
    assert!(completed(&live.turn("u5", "after cancellation").await));
    live.close().await;
    let after = if from_flag { 5 } else { 4 };
    extends(&provider, 2, after);
    assert!(
        last_message_lines(&provider.body(2))
            .iter()
            .any(|line| line == "Sent:")
    );
    assert!(
        !last_message_lines(&provider.body(after))
            .iter()
            .any(|line| line == "Sent:")
    );
}

#[tokio::test]
async fn a_withdrawal_preserves_a_pending_resume_flag_without_promoting_it_to_session() {
    Box::pin(check_withdrawn_time(Layer::Flag)).await;
}

#[tokio::test]
async fn a_withdrawal_preserves_a_pending_saved_path_without_promoting_it_to_session() {
    Box::pin(check_withdrawn_time(Layer::Config)).await;
}

#[tokio::test]
async fn a_withdrawal_preserves_a_pending_ttl_that_matches_the_keep_warm_hold() {
    use CacheTtl::{FiveMinutes, OneHour};

    for (setting, next) in [(FiveMinutes, OneHour), (OneHour, FiveMinutes)] {
        let store = MemoryStore::default();
        let provider = hanging();
        provider.knobs(|k| k.keeps_warm = Some(true));
        let mut agent = other_without_native(&store, &provider).with_clock(Arc::new(StillClock));
        agent.session.cache_ttl = setting;
        let (mut agent, _) = crate::agents::attach_test_tree(agent, true);
        assert!(agent.agents.marked());
        agent.hold_warm_ttl();
        assert_eq!(agent.session.cache_ttl, CacheTtl::OneHour);
        assert_eq!(agent.cache_ttl_setting(), setting);
        let mut live = Live::start(agent);
        compacted_with_a_turn(&mut live).await;
        change(&mut live, 3, Some("other"), None).await;
        ask(
            &mut live,
            4,
            vec![
                SettingChange::named("cache_ttl", SettingValue::Text(next.as_str().into()))
                    .unwrap(),
            ],
        )
        .await;
        start_switch(&mut live, "u3", "third").await;
        let withdrawn = cancel_switch(&mut live).await;
        live.close().await;

        let AgentEvent::SettingsChanged { cache, changes, .. } = withdrawn else {
            panic!("{withdrawn:?}");
        };
        assert_eq!(cache, CacheEffect::Kept);
        assert!(matches!(
            logged_withdrawal(&store),
            LogEvent::SettingsChanged {
                cache: CacheEffect::Kept,
                ..
            }
        ));
        if next == OneHour {
            let (_, resumed) = resume_withdrawal(&store, &provider, identity);
            assert!(!resumed.agents.marked());
            let mut live = Live::start(resumed);
            assert!(completed(&live.turn("u4", "fourth").await));
            live.close().await;
            extends(&provider, 2, 4);
            assert_eq!(provider.body(4)["cache_control"]["ttl"], "1h");
        }
        let ttl = changes
            .iter()
            .find(|c| c.target.spec().name == "cache_ttl")
            .unwrap();
        assert_eq!(ttl.value, text(next.as_str()));
        assert_eq!(ttl.cache, Some(CacheEffect::Kept));
    }
}

#[tokio::test]
async fn a_switch_accepted_while_the_compaction_runs_is_withdrawn_too() {
    let store = MemoryStore::default();
    let provider = hanging();
    let mut live = Live::start(other_without_native(&store, &provider));
    compacted_with_a_turn(&mut live).await;
    change(&mut live, 3, Some("other"), None).await;
    start_switch(&mut live, "u3", "third").await;
    change_model(&mut live, 4, "claude-sonnet-5-5", None).await;
    let withdrawn = cancel_switch(&mut live).await;
    assert!(completed(&live.turn("u4", "fourth").await));
    let (agent, _) = live.close().await;
    assert!(matches!(
        &withdrawn,
        AgentEvent::SettingsChanged { model, endpoint, .. }
            if model == "claude-opus-5-5" && endpoint == "env"
    ));
    assert!(agent.pending_settings().is_none());
    assert_eq!(agent.session.model, "claude-opus-5-5");
    assert_eq!(agent.endpoint_name(), "env");
    assert_eq!(provider.body(4)["model"], "claude-opus-5-5");
    assert_rebuilds(&store, &agent);
}

#[tokio::test]
async fn a_withdrawal_logs_the_tools_of_the_pair_it_returns_to() {
    let store = MemoryStore::default();
    let provider = hanging();
    let config = "[endpoints.env.models.\"claude-opus-5-5\"]\nweb_search = [\"web_search_20250305\"]\n\n[endpoints.other.models.\"claude-opus-5-5\"]\nnative_compaction = false\nweb_search = []\n";
    let agent = two_endpoints(logged(provider.clone(), &store), provider.clone())
        .with_model_settings(models(config))
        .with_web_search(true);
    let mut live = Live::start(agent);
    compacted_with_a_turn(&mut live).await;
    change(&mut live, 3, Some("other"), None).await;
    start_switch(&mut live, "u3", "third").await;
    cancel_switch(&mut live).await;
    let (agent, _) = live.close().await;
    let digests: Vec<Option<String>> = pick!(
        log_events(&store),
        LogEvent::SettingsChanged { tools_sha256, .. } => tools_sha256
    );
    let [Some(switched), Some(back)] = digests.as_slice() else {
        panic!("{digests:?}");
    };
    assert_ne!(switched, back);
    let LogEvent::SettingsChanged {
        tools,
        tools_sha256: Some(logged),
        ..
    } = logged_withdrawal(&store)
    else {
        panic!("no tools on the withdrawal");
    };
    assert_eq!(&logged, back);
    assert!(tools.iter().any(|t| t == "web_search"), "{tools:?}");
    assert_rebuilds(&store, &agent);
}

#[tokio::test]
async fn only_the_switching_entry_carries_the_quote() {
    let store = MemoryStore::default();
    let provider = scripted(vec![
        answer("Hello.", 1_000),
        compaction(SUMMARY),
        answer("Second.", 300),
    ]);
    let mut live = Live::start(other_without_native(&store, &provider));
    compacted_with_a_turn(&mut live).await;
    let effort_only = ask(
        &mut live,
        3,
        ClientCommand::shortcut_changes(None, None, Some(Effort::Low)),
    )
    .await;
    let both = ask(
        &mut live,
        4,
        ClientCommand::shortcut_changes(Some("other".into()), None, Some(Effort::High)),
    )
    .await;
    live.close().await;
    let AgentEvent::SettingsChanged { changes, .. } = &effort_only else {
        panic!("{effort_only:?}");
    };
    assert!(changes.iter().all(|c| c.consequence.is_none()));
    let AgentEvent::SettingsChanged { changes, .. } = &both else {
        panic!("{both:?}");
    };
    let quoted: Vec<&str> = changes
        .iter()
        .filter(|c| c.consequence.is_some())
        .map(|c| c.target.spec().name)
        .collect();
    assert_eq!(quoted, ["endpoint"]);
    assert!(matches!(
        changes
            .iter()
            .find(|c| matches!(&c.target, SettingTarget::Name(n) if n.spec().name == "endpoint"))
            .and_then(|c| c.consequence.clone()),
        Some(Consequence::CompactsBeforeSwitch { estimate_micros, .. }) if estimate_micros > 0
    ));
}

#[tokio::test]
async fn the_quotes_are_sorted_stable_and_size_the_head_the_convert_installs() {
    let store = MemoryStore::default();
    let provider = scripted(vec![
        answer("Hello.", 1_000),
        compaction(SUMMARY),
        answer("Other.", 300),
    ]);
    let config = "[endpoints.zeta.models.\"claude-opus-5-5\"]\nnative_compaction = false\n\n[endpoints.other.models.\"claude-opus-5-5\"]\nnative_compaction = false\n\n[endpoints.env.models.\"claude-sonnet-5-5\"]\nnative_compaction = false\n\n[endpoints.env.models.\"claude-haiku-5-5\"]\nnative_compaction = false\n";
    let connection = |name: &str| Connection {
        name: name.into(),
        provider: provider.clone(),
        context: LogContext {
            endpoint_name: name.into(),
            ..log_context()
        },
        priced: true,
    };
    let agent = logged(provider.clone(), &store)
        .with_connections(
            vec![connection("env"), connection("zeta"), connection("other")],
            vec![],
            "env",
        )
        .with_model_settings(models(config));
    let mut live = Live::start(agent);
    live.turn("u1", "first").await;
    live.compact(2, None).await;
    let first = describe(&mut live, 3).await;
    let again = describe(&mut live, 4).await;
    assert_eq!(first, again);
    let keys: Vec<(u8, String)> = first
        .iter()
        .map(|q| match &q.target {
            SwitchTarget::Model(m) => (0, m.clone()),
            SwitchTarget::Endpoint(e) => (1, e.clone()),
            SwitchTarget::Pair { endpoint, model } => (2, format!("{endpoint}\n{model}")),
            SwitchTarget::Other(v) => (3, v.to_string()),
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    let at = |key: (u8, &str)| {
        keys.iter()
            .position(|k| k.0 == key.0 && k.1 == key.1)
            .unwrap()
    };
    assert!(at((0, "claude-haiku-5-5")) < at((0, "claude-sonnet-5-5")));
    assert!(at((0, "claude-sonnet-5-5")) < at((1, "other")));
    assert!(at((1, "other")) < at((1, "zeta")));
    let quoted = first
        .iter()
        .find_map(|q| match (&q.target, &q.consequence) {
            (
                SwitchTarget::Endpoint(e),
                Some(Consequence::CompactsBeforeSwitch { head_tokens, .. }),
            ) if e == "other" => Some(*head_tokens),
            _ => None,
        })
        .unwrap();
    change(&mut live, 5, Some("other"), None).await;
    assert!(completed(&live.turn("u2", "second").await));
    let (agent, _) = live.close().await;
    let head = log_events(&store)
        .into_iter()
        .find_map(|e| match e {
            LogEvent::ContextCompacted {
                trigger: CompactionTrigger::Convert,
                head,
                ..
            } => Some(head),
            _ => None,
        })
        .unwrap();
    assert_eq!(quoted, crate::context::blocks_tokens(&head.content));
    assert_rebuilds(&store, &agent);
}
