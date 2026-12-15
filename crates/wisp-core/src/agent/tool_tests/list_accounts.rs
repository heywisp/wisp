use wisp_protocol::plan_usage::{
    Availability, Percent, PlanTier, PlanUsage, UsageScope, UsageSource, UsageWindow,
};
use wisp_protocol::settings::{CredentialKind, EndpointSummary, SettingValue, Target};

use super::list_settings::{KEY, KEY_SHAPED, connection, layers, results};
use super::*;
use crate::endpoints::ProviderKind;
use crate::plan_usage::{Display, PlanUsageCache};
use crate::settings::Given;
use crate::settings::host::StartLayers;
use wisp_plugin_menus::ACCOUNTS;

const NOW: i64 = 1_800_000_000;
const GATEWAY_HOST: &str = "gateway-canary.example.invalid";
const REASON: &str = "REASON-CANARY: ~/private/keys.toml line 3";
const KEY_MODEL: &str = "claude-pasted0123456789key";

pub(super) fn summary(
    name: &str,
    provider: &str,
    credential: &str,
    official: bool,
) -> EndpointSummary {
    EndpointSummary {
        name: name.into(),
        provider: provider.into(),
        credential: Some(match credential {
            "api_key" => CredentialKind::ApiKey,
            other => CredentialKind::Other(other.into()),
        }),
        official: Some(official),
        host: (!official).then(|| GATEWAY_HOST.into()),
        priced: true,
        ..EndpointSummary::default()
    }
}

fn summaries() -> Vec<EndpointSummary> {
    vec![
        summary("claude-work", "anthropic", "anthropic_subscription", true),
        EndpointSummary {
            default: true,
            ..summary("claude-api", "anthropic", "api_key", true)
        },
        summary(KEY_SHAPED, "openai", "chatgpt_subscription", true),
        EndpointSummary {
            unavailable: Some(REASON.into()),
            ..summary("corp", "anthropic", "api_key", false)
        },
    ]
}

fn five_hour() -> PlanUsage {
    let mut usage = PlanUsage::new(
        None,
        vec![UsageWindow {
            key: "five_hour".into(),
            label: "5-hour".into(),
            duration_seconds: Some(18_000),
            scope: UsageScope::All,
            used_percent: Some(Percent::try_from(43.0).unwrap()),
            resets_at: Some(NOW + 7_800),
            observed_at: NOW,
            source: UsageSource::UsageEndpoint,
        }],
    )
    .unwrap();
    usage.plan_tier = Some(PlanTier::Pro);
    usage
}

fn listing_on(
    provider: Arc<Fake>,
    chatgpt: Arc<Fake>,
    env: &Env,
    cache: &PlanUsageCache,
    clock: Arc<dyn crate::clock::Clock>,
) -> Agent {
    let session = SessionConfig {
        model: KEY_MODEL.into(),
        ..default_session()
    };
    Agent::new(provider.clone(), session)
        .with_clock(clock)
        .with_tools(crate::tool::testkit::bundled(&[ACCOUNTS]), env.workspace())
        .with_platform("Linux")
        .with_resources(None)
        .with_cancel_grace(Duration::from_millis(300))
        .with_connections(
            vec![
                connection("claude-work", provider.clone()),
                connection(KEY_SHAPED, chatgpt.clone()),
            ],
            Vec::new(),
            "claude-work",
        )
        .with_start_layers(StartLayers {
            endpoints: summaries(),
            ..layers()
        })
        .with_plan_usage(cache.clone(), Display::Enabled)
}

fn listing(provider: Arc<Fake>, env: &Env) -> (Agent, PlanUsageCache) {
    let cache = PlanUsageCache::default();
    let chatgpt = own_list();
    let agent = listing_on(
        provider.clone(),
        chatgpt.clone(),
        env,
        &cache,
        TickingClock::new(),
    );
    let work = cache.bind("claude-work", provider).unwrap();
    cache.observe("claude-work", work, Ok(five_hour()), NOW);
    let chatgpt = cache.bind(KEY_SHAPED, chatgpt).unwrap();
    let limited = PlanUsage::new(Some(Availability::Limited), Vec::new()).unwrap();
    cache.observe(KEY_SHAPED, chatgpt, Ok(limited), NOW);
    (agent, cache)
}

fn own_list() -> Arc<Fake> {
    let knobs = crate::agent::testing::Knobs {
        list: Some(Arc::new(crate::models::list::tests::sample())),
        ..Default::default()
    };
    Fake::with(knobs, [])
}

fn rows(result: &str) -> Vec<Vec<&str>> {
    let mut rows: Vec<Vec<&str>> = Vec::new();
    for line in result.lines() {
        match (
            line.strip_prefix("- "),
            line.strip_prefix("  "),
            rows.last_mut(),
        ) {
            (Some(row), _, _) => rows.push(vec![row]),
            (None, Some(more), Some(row)) => row.push(more),
            _ => {}
        }
    }
    rows
}

#[tokio::test]
async fn list_accounts_reads_the_summaries_models_and_cached_limits_and_never_a_secret() {
    let env = Env::new("list-accounts");
    let scripted = scripted(vec![
        uses(&[call("a1", ACCOUNTS, json!({}))]),
        done("listed"),
        uses(&[call("a2", ACCOUNTS, json!({}))]),
        done("listed again"),
        uses(&[call("a3", ACCOUNTS, json!({}))]),
        done("listed while held"),
        uses(&[call("a4", ACCOUNTS, json!({}))]),
        done("listed after hold"),
    ]);
    let (mut agent, _cache) = listing(scripted.clone(), &env);
    agent
        .settings
        .layers
        .endpoints
        .push(summary("agy", "antigravity", "antigravity_app", true));
    let (outcome, events) = turn(&mut agent, "which accounts do I have").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{events:#?}"
    );
    let claude_usage = wisp_protocol::settings::find("claude_usage").unwrap();
    agent.settings.session = vec![Given {
        target: Target::Name(claude_usage),
        value: SettingValue::Bool(false),
        origin: "test".into(),
    }];
    let (_, later) = turn(&mut agent, "and now").await;
    let found: Vec<String> = results(&events)
        .into_iter()
        .chain(results(&later))
        .collect();
    assert_eq!(found.len(), 2, "{events:#?}");
    let pair = agent.next_pair();
    let model = wisp_protocol::shown_model(&pair.model);
    assert!(
        found[0].starts_with(&format!(
            "You run on claude-work, model {model}, effort {}. New chats start on claude-api.\n5 accounts:\n",
            pair.effort.as_str()
        )),
        "{}",
        found[0]
    );
    let entries = agent.model_entries();
    let offers = wisp_protocol::settings::offers(&entries);
    let chat = crate::agent::settings::chat(&pair.model);
    let kinds = [
        (
            ProviderKind::Anthropic,
            wisp_protocol::Billing::AnthropicPlan,
            false,
        ),
        (
            ProviderKind::Anthropic,
            wisp_protocol::Billing::Metered,
            false,
        ),
        (
            ProviderKind::OpenAi,
            wisp_protocol::Billing::ChatGptPlan,
            false,
        ),
        (
            ProviderKind::Anthropic,
            wisp_protocol::Billing::Metered,
            true,
        ),
    ];
    let listed = rows(&found[0]);
    assert_eq!(listed.len(), 5, "{}", found[0]);
    for ((row, summary), (provider, billing, gateway)) in listed.iter().zip(summaries()).zip(kinds)
    {
        let name = crate::agents::endpoints::plain(&summary.name);
        let kind = crate::agents::endpoints::account_kind(provider, billing, gateway);
        assert!(row[0].starts_with(&format!("{name} · {kind}")), "{row:?}");
        let own = (summary.name == KEY_SHAPED).then(|| own_list().model_list().unwrap().offers());
        let models: Vec<String> = wisp_protocol::settings::offered(
            &offers,
            wisp_protocol::settings::Landing::new(
                &summary.provider,
                own.as_deref().unwrap_or_default(),
                summary.complete,
                summary.default_model.as_deref(),
            ),
            chat,
        )
        .iter()
        .map(|id| wisp_protocol::shown_model(id).to_owned())
        .collect();
        assert_eq!(row[1], format!("models: {}", models.join(", ")), "{row:?}");
    }
    assert_eq!(
        listed[2][1], "models: gpt-6.1-sol, gpt-new",
        "{:?}",
        listed[2]
    );
    assert!(
        listed[0][2].starts_with("limits used, read ") && listed[0][2].contains("5-hour 43%"),
        "{:?}",
        listed[0]
    );
    assert_eq!(listed[1].len(), 2, "an API account has no limits line");
    assert_eq!(
        listed[2][2], "limits: limit reached",
        "another provider's subscription"
    );
    assert!(listed[3][0].ends_with("unavailable (/account says why)"));
    let disabled = rows(&found[1]);
    assert_eq!(
        disabled[0][2],
        "limits: Claude usage is off (claude_usage in /config)"
    );
    assert_eq!(disabled[2][2], "limits: limit reached");
    assert!(
        listed[4][0] == "agy · Antigravity subscription"
            && !listed[4].iter().any(|l| l.starts_with("limits")),
        "{:?}",
        listed[4]
    );
    let basics = agent.account_basics();
    assert!(
        basics
            .iter()
            .find(|(s, ..)| s.name == "agy")
            .unwrap()
            .2
            .is_none()
    );
    assert_eq!(model, wisp_protocol::NOT_SHOWN);
    assert!(listed[0][1].contains(model), "{:?}", listed[0]);
    for text in &found {
        for hidden in [
            KEY,
            KEY_SHAPED,
            KEY_MODEL,
            "CANARY",
            "Pro",
            GATEWAY_HOST,
            "private",
        ] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }
    assert_eq!(scripted.plan_usage_calls(), 0, "no lookup started");
    let requests = scripted.sent();
    assert_eq!(requests.len(), 4);
    let first = &requests[0];
    assert_eq!(
        first
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        [ACCOUNTS]
    );
    for recorded in &requests {
        assert_eq!(
            serde_json::to_string(&recorded.tools).unwrap(),
            serde_json::to_string(&first.tools).unwrap()
        );
        assert_eq!(recorded.session.system, first.session.system);
    }
    for (later, earlier) in requests.iter().skip(1).zip(&requests) {
        assert_eq!(
            later.messages[..earlier.messages.len()],
            earlier.messages[..],
            "a call appends only its result"
        );
    }
    agent.settings.session.clear();
    crate::session::register_secrets(["work".into()]);
    agent = crate::plugin::testing::with_test_hooks(agent, vec![hold_after("a4", &["new"])]);
    let (_, early) = turn(&mut agent, "held account").await;
    let (_, late) = turn(&mut agent, "held model").await;
    let sent = scripted.sent();
    let provider = |at: usize| super::results(sent[at].messages.last().unwrap())[0].1;
    for text in [results(&early)[0].as_str(), provider(5)] {
        assert!(
            text.contains("claude-[redacted]") && text.contains("5-hour 43%"),
            "{text}"
        );
        assert!(!text.contains("claude-work"));
    }
    for text in [results(&late)[0].as_str(), provider(7)] {
        assert!(text.contains("gpt-[redacted]"), "{text}");
        assert!(!text.contains("gpt-new"));
    }
}

#[tokio::test]
async fn list_accounts_reads_the_shared_record_and_starts_one_lookup_for_a_stale_reading() {
    let env = Env::new("list-accounts-record");
    let list = |id: &str| [uses(&[call(id, ACCOUNTS, json!({}))]), done("listed")];
    let steps: Vec<_> = ["a1", "a2", "a3"].into_iter().flat_map(list).collect();
    let knobs = Knobs {
        media: true,
        plan_usage: Some(five_hour()),
        billing: Some(wisp_protocol::Billing::AnthropicPlan),
        ..Knobs::default()
    };
    let work = Fake::with(knobs.clone(), steps);
    let chatgpt = own_list();
    let folder = tempfile::tempdir().unwrap();
    let cache = PlanUsageCache::shared(folder.path().to_path_buf());
    let clock = Arc::new(crate::clock::StillClock);
    let mut agent = listing_on(work.clone(), chatgpt.clone(), &env, &cache, clock);
    let earlier = ShiftedClock::at("2026-10-21T00:00:00Z".parse().unwrap(), None);
    PlanUsageCache::shared(folder.path().to_path_buf())
        .lookup(
            "claude-work",
            Fake::with(knobs, []),
            Arc::new(earlier),
            false,
        )
        .await;
    let claude_usage = wisp_protocol::settings::find("claude_usage").unwrap();
    agent.settings.session = vec![Given {
        target: Target::Name(claude_usage),
        value: SettingValue::Bool(false),
        origin: "test".into(),
    }];
    agent.settings.layers.endpoints[2].expired = true;
    let (_, skipped) = turn(&mut agent, "which accounts do I have").await;
    let skipped = results(&skipped).remove(0);
    assert!(!rows(&skipped)[2][2].contains("checking"), "{skipped}");
    assert_eq!(
        (work.plan_usage_calls(), chatgpt.plan_usage_calls()),
        (0, 0)
    );
    agent.settings.session.clear();
    let (_, first) = turn(&mut agent, "and now").await;
    let first = results(&first).remove(0);
    let listed = rows(&first);
    assert!(
        listed[0][2].starts_with("limits used, read ")
            && listed[0][2].contains("5-hour 43%")
            && listed[0][2].ends_with(" · checking now"),
        "{:?}",
        listed[0]
    );
    let quiet = |name: &str, fake: &Arc<Fake>| {
        fake.plan_usage_calls() == 1 && cache.state(name, NOW).is_some_and(|s| !s.loading)
    };
    within("the lookup", async {
        while !quiet("claude-work", &work) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    agent.settings.layers.endpoints[2].expired = false;
    let (_, later) = turn(&mut agent, "and again").await;
    let later = results(&later).remove(0);
    let listed = rows(&later);
    assert!(
        listed[0][2].starts_with("limits used, read ") && !listed[0][2].contains("checking"),
        "{:?}",
        listed[0]
    );
    assert_eq!(listed[2][2], "limits: checking now");
    within("the lookup", async {
        while !quiet(KEY_SHAPED, &chatgpt) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(work.plan_usage_calls(), 1);
    for text in [&skipped, &first, &later] {
        for hidden in [KEY, KEY_SHAPED, KEY_MODEL, "CANARY", "Pro", GATEWAY_HOST] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }

    let label = "held-usage-label-canary";
    let scope = "held-usage-scope-canary";
    let mut reading = five_hour();
    reading.windows[0].label = label.into();
    reading.windows.push(UsageWindow {
        key: "scoped".into(),
        label: "Weekly".into(),
        scope: UsageScope::Model(scope.into()),
        ..reading.windows[0].clone()
    });
    let generation = cache.bind("claude-work", work.clone()).unwrap();
    cache.observe("claude-work", generation, Ok(reading), NOW);
    let menus = crate::plugin::host::MENUS_PLUGIN;
    let refreshable = agent.call_view(menus).unwrap();
    agent.settings.layers.endpoints[0].expired = true;
    let expired = agent.call_view(menus).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let count = |list: &wisp_plugin_api::config::AccountList| {
        list.rows[0].limits.as_ref().unwrap().windows.len()
    };
    for view in [&refreshable, &expired] {
        assert_eq!(count(&view.accounts.list(&cancel).await), 2);
    }
    crate::session::register_secrets([label.to_owned()]);
    for view in [&refreshable, &expired] {
        let rows = view.accounts.list(&cancel).await;
        assert_eq!(count(&rows), 1);
        assert_eq!(
            rows.rows[0].limits.as_ref().unwrap().windows[0].label,
            "Weekly"
        );
    }
    crate::session::register_secrets([scope.to_owned(), "work".into()]);
    for view in [&refreshable, &expired] {
        let rows = view.accounts.list(&cancel).await;
        assert_eq!(count(&rows), 0);
        assert_eq!(rows.rows[0].name, "claude-work");
    }
    assert!(!cache.cached("claude-work", NOW).unwrap().loading);
    assert_eq!(
        work.plan_usage_calls(),
        1,
        "no lookup started for the fresh reading"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn esc_stops_the_turn_while_a_sign_in_read_has_not_answered() {
    let env = Env::new("list-accounts-esc");
    let scripted = scripted(vec![uses(&[call("a1", ACCOUNTS, json!({}))])]);
    let (mut agent, _cache) = listing(scripted.clone(), &env);
    let host = crate::endpoints::testing::AuthHost::new();
    *host.stall.lock().unwrap() = Some(Duration::from_secs(5));
    agent.queue.endpoints = Some(host.clone());
    let started = std::time::Instant::now();
    let (outcome, events) = turn_with(
        &mut agent,
        "which accounts do I have",
        Some(|e| matches!(e, AgentEvent::ToolCallStarted { .. })),
    )
    .await;
    assert!(
        matches!(outcome, TurnOutcome::Cancelled { .. }),
        "{events:#?}"
    );
    assert!(
        started.elapsed() < crate::plugin::host::accounts::SIGN_IN_WAIT,
        "{:?}",
        started.elapsed()
    );
    let found = results(&events);
    assert!(
        found.len() == 1 && found[0].starts_with("You run on claude-work"),
        "the call answers its cancel with the list: {found:?}"
    );
}

const BATCH_SHORT: &str = "work";
const BATCH_LONG: &str = "CANARYLateBatchCredentialValue";
const BATCH_AFTER: &str = "CANARYHeldOnlyAfterBatchCommit";

pub(super) fn hold_after(
    call: &'static str,
    secrets: &'static [&'static str],
) -> (String, crate::plugin::Make) {
    use crate::plugin::testing::{hook_body, hook_source};
    use wisp_plugin_api::hooks::{Event, Reply};

    hook_source(
        "aa",
        &hook_body("h", "after-tool", ""),
        Arc::new(move |_, _, event| {
            if matches!(event, Event::AfterTool(ref result) if result.call_id == call) {
                crate::session::register_secrets(secrets.iter().map(|secret| (*secret).to_owned()));
            }
            Box::pin(async { Reply::None })
        }),
        &wisp_plugin_testkit::hooks::Calls::default(),
    )
}

async fn batch_agent(provider: Arc<Fake>, env: &Env, removed: bool) -> Agent {
    let menus = wisp_plugin_menus::bundled();
    let make: crate::plugin::Make = Arc::new(move |host| (menus.instantiate)(host));
    let mut config = crate::plugin::PluginConfig::default();
    let mut layers = StartLayers {
        endpoints: summaries(),
        ..layers()
    };
    if removed {
        config.switches.removed.insert("menus".into());
        layers.flags.push(crate::plugin::testing::plugin_flag(
            "menus",
            wisp_protocol::settings::INSTALLED_KEY,
            false,
        ));
    }
    let skill = wisp_plugin_api::index::Entry {
        kind: wisp_plugin_api::index::Kind::Skill,
        name: "batch-guide".into(),
        summary: "Test guide".into(),
        text: "Placeholder skill text".into(),
    };
    let skill =
        crate::plugin::testing::index_source("bb", Arc::new(Mutex::new(vec![skill])), false);
    let tools: &[_] = if removed {
        &["echo"]
    } else {
        &[ACCOUNTS, "echo"]
    };
    super::tool_hooks::searchable_with(
        provider.clone(),
        env,
        vec![
            (menus.manifest.to_owned(), make),
            hold_after("last", &[BATCH_SHORT, BATCH_LONG]),
            skill,
        ],
        tools,
        tools,
        &config,
    )
    .await
    .with_connections(
        vec![connection("claude-work", provider)],
        Vec::new(),
        "claude-work",
    )
    .with_start_layers(layers)
}

async fn live_batch(env: &Env) -> (Agent, Arc<Fake>, MemoryStore) {
    let provider = scripted(vec![
        uses(&[
            call("direct", ACCOUNTS, json!({})),
            call("forwarded", "use", json!({"name":ACCOUNTS})),
            call(
                "control",
                "echo",
                json!({"text":format!("claude-{BATCH_SHORT} {BATCH_SHORT} {BATCH_LONG} {BATCH_AFTER}")}),
            ),
            call("last", "echo", json!({"text":"last"})),
        ]),
        done("listed"),
        done("later"),
    ]);
    let store = MemoryStore::default();
    let mut agent = batch_agent(provider.clone(), env, false).await.with_log(
        SessionLog::new(Box::new(store.clone()), "s1"),
        log_context(),
    );
    let (_, events) = turn(&mut agent, "list accounts").await;
    assert!(results(&events)[0].contains("claude-work"));
    (agent, provider, store)
}

fn batch(messages: &[Message]) -> &Message {
    messages
        .iter()
        .rev()
        .find(|message| !super::results(message).is_empty())
        .unwrap()
}

fn check_batch(message: &Message) {
    use wisp_tool_text::output::HELD_KEY_NOTE;
    let results = super::results(message);
    for (id, text, error) in &results[..3] {
        assert!(!error && !text.contains(BATCH_LONG), "{id}: {text}");
        assert_eq!(text.lines().last(), Some(HELD_KEY_NOTE), "{id}: {text}");
        assert_eq!(text.matches(HELD_KEY_NOTE).count(), 1, "{id}: {text}");
        assert_eq!(text.contains(BATCH_SHORT), *id == "control", "{id}: {text}");
    }
}

fn check_batch_rebuild(agent: &Agent, store: &MemoryStore) {
    let records = records(store);
    let rebuilt = rebuild_history(records.iter().map(|record| &record.event), no_images).unwrap();
    assert_eq!(rebuilt.messages, *agent.history());
}

#[tokio::test]
async fn a_name_held_while_a_later_call_runs_is_masked_where_the_batch_is_committed() {
    use crate::test_guard::prefix;
    let env = Env::new("held-at-batch-commit");
    let (mut agent, provider, store) = live_batch(&env).await;
    check_batch(batch(&provider.sent()[1].messages));
    crate::session::register_secrets([BATCH_AFTER.to_owned()]);
    turn(&mut agent, "again").await;
    let bodies = provider
        .texts()
        .iter()
        .map(|text| serde_json::from_str(text).unwrap())
        .collect::<Vec<_>>();
    prefix::assert_prefix_stable(&bodies, None);
    check_batch_rebuild(&agent, &store);
}

#[tokio::test]
async fn a_batch_finished_before_a_hold_is_committed_the_same_live_and_after_a_crash() {
    use crate::test_guard::{continued, prefix};
    use wisp_protocol::log::LoggedBlock;
    let env = Env::new("held-at-crash");
    let (_, live, saved) = live_batch(&env).await;
    let is_batch = |event: &LogEvent| {
        matches!(event, LogEvent::MessageCommitted { message, .. }
        if message.content.iter().any(|block| matches!(block, LoggedBlock::ToolResult { .. })))
    };
    let committed = |rows: &[LogRecord]| {
        rows.iter()
            .find_map(|row| match &row.event {
                LogEvent::MessageCommitted { message, .. } if is_batch(&row.event) => {
                    Some(message.clone())
                }
                _ => None,
            })
            .unwrap()
    };
    let live_rows = records(&saved);
    let cut = before(&live_rows, is_batch);
    let live_sent = live.sent();
    let expected = batch(&live_sent[1].messages);
    let live_commit = committed(&live_rows);
    check_batch(expected);
    for removed in [false, true] {
        let provider = scripted(vec![done("after")]);
        let (store, log) = continued(&cut);
        let mut agent = batch_agent(provider.clone(), &env, removed)
            .await
            .with_log(log, log_context());
        if removed {
            assert!(agent.runnable_tool(ACCOUNTS).is_none());
            assert_eq!(
                agent.forward_call("use", &json!({"name":ACCOUNTS})),
                Ok(None)
            );
        }
        assert_eq!(
            agent.hooks.host.as_ref().unwrap().index_kind("batch-guide"),
            Some(wisp_plugin_api::index::Kind::Skill)
        );
        let checks = [
            (ACCOUNTS, json!({}), true),
            ("use", json!({"name":ACCOUNTS}), true),
            ("echo", json!({}), false),
            ("use", json!({"name":"echo"}), false),
            ("use", json!({"name":"batch-guide"}), true),
            ("use", json!({"name":"unindexed"}), true),
            ("use", json!({"name":12}), true),
        ];
        agent.history.push(Message {
            role: Role::Assistant,
            content: checks
                .iter()
                .enumerate()
                .map(|(i, (name, input, _))| ContentBlock::ToolUse {
                    id: i.to_string(),
                    name: (*name).into(),
                    input: input.clone(),
                })
                .collect(),
        });
        for (i, (_, _, want)) in checks.iter().enumerate() {
            assert_eq!(agent.names_call(&i.to_string()), *want);
        }
        for duplicate in [
            ContentBlock::ToolUse {
                id: "2".into(),
                name: ACCOUNTS.into(),
                input: json!({}),
            },
            ContentBlock::Opaque {
                provider: "anthropic".into(),
                raw: json!({"type":"tool_use", "id":"2", "name":ACCOUNTS, "input":{}}),
                deltas: Vec::new(),
            },
        ] {
            agent.history.last_mut().unwrap().content.push(duplicate);
            assert!(
                agent.names_call("2"),
                "an ordinary call sharing an ID does not prove attribution"
            );
            agent.history.last_mut().unwrap().content.pop();
        }
        assert!(agent.names_call("absent"));
        agent.history.pop();
        let mut agent = agent.resume(&cut, 0).unwrap();
        turn(&mut agent, "after crash").await;
        let sent = provider.sent();
        let request = batch(&sent[0].messages);
        check_batch(request);
        let repaired = committed(&records(&store));
        if removed {
            assert_eq!(&repaired.content[..3], &live_commit.content[..3]);
            assert_eq!(&request.content[..3], &expected.content[..3]);
        } else {
            assert_eq!(repaired, live_commit);
            let bodies = [&live.texts()[0], &provider.texts()[0]]
                .map(|text| serde_json::from_str(text).unwrap());
            prefix::assert_prefix_stable(&bodies, None);
        }
        check_batch_rebuild(&agent, &store);
    }
}

#[tokio::test]
async fn finish_records_recheck_named_results_at_the_checked_append() {
    use wisp_tool_text::output::HELD_KEY_NOTE;
    let env = Env::new("finish-check");
    let store = MemoryStore::default();
    let mut agent = batch_agent(scripted(Vec::new()), &env, false)
        .await
        .with_log(
            SessionLog::new(Box::new(store.clone()), "s1"),
            log_context(),
        );
    agent.track = Some(TurnTrack::new(1));
    let (events, _received) = mpsc::channel(16);
    for (name, input) in [
        (ACCOUNTS, json!({})),
        ("use", json!({"name":ACCOUNTS})),
        ("unknown-tool", json!({})),
    ] {
        crate::session::reset_held_for_test();
        agent.history.push(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: name.into(),
                name: name.into(),
                input,
            }],
        });
        let mut finished = Finished::synthetic(
            ToolOutcome::Completed {
                is_error: false,
                exit: None,
            },
            "nightlySaveQ5build".into(),
        );
        finished.result = Some(finished.text.clone());
        crate::session::BEFORE_CHECKED_RECORD
            .set(Some(|| crate::session::register_secrets(["SaveQ5".into()])));
        let body = agent
            .finish_tool_call(&events, name, &finished, 0, &[], false)
            .await;
        assert_eq!(body, format!("nightly[redacted]build\n{HELD_KEY_NOTE}"));
        assert!(log_events(&store).iter().any(|event| matches!(event,
            LogEvent::ToolCallFinished { call_id, result: Some(saved), notes, .. }
            if call_id == name && saved == "nightly[redacted]build" && notes.as_ref().is_some_and(|notes| notes.as_slice() == [HELD_KEY_NOTE]))));
    }
}

#[tokio::test]
async fn batch_reclassifies_a_forward_target_that_became_held_before_commit() {
    use crate::resume::RepairedCall;
    use wisp_tool_text::output::HELD_KEY_NOTE;
    let env = Env::new("forward-commit-hold");
    let mut agent = batch_agent(scripted(Vec::new()), &env, false).await;
    agent.history.push(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "forwarded".into(),
            name: "use".into(),
            input: json!({"name":"echo"}),
        }],
    });
    assert!(!agent.names_call("forwarded"));
    let text = "Output: nightlyechobuild";
    crate::session::BEFORE_CHECKED_RECORD
        .set(Some(|| crate::session::register_secrets(["echo".into()])));
    let live = agent.accept_tool_results(
        vec![ContentBlock::ToolResult {
            tool_use_id: "forwarded".into(),
            content: vec![ContentBlock::Text { text: text.into() }],
            is_error: false,
        }],
        &[],
    );
    assert_eq!(
        super::results(&live)[0].1,
        format!("Output: nightly[redacted]build\n{HELD_KEY_NOTE}")
    );
    agent.history.pop();
    let (events, _received) = mpsc::channel(16);
    agent
        .commit_repaired(
            &[(
                RepairedCall {
                    call_id: "forwarded".into(),
                    text: text.into(),
                    is_error: false,
                    interrupted_question: false,
                    attachments: Vec::new(),
                },
                false,
            )],
            &events,
        )
        .await;
    assert_eq!(agent.history.last(), Some(&live));
}
