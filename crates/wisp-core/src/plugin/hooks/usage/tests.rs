use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use tokio::sync::{Semaphore, mpsc};
use wisp_plugin_api::hooks::{Event, Reply};
use wisp_plugin_api::usage::UsageState;
use wisp_plugin_testkit::hooks::{self, Calls, Render, Script};
use wisp_protocol::plan_usage::{Percent, PlanUsage, UsageScope, UsageSource, UsageWindow};

use super::*;
use crate::agent::testing::{Fake, Knobs};
use crate::clock::ShiftedClock;
use crate::plugin::host::{AccountBasis, Snapshot, UsageAccount};
use crate::plugin::slots::SlotLane;
use crate::plugin::{PluginConfig, Registry};
use crate::test_guard::within;

const NOW: i64 = 1_800_000_000;

struct Lanes {
    cache: PlanUsageCache,
    generation: crate::plan_usage::Generation,
    host: Arc<KernelHost>,
    slots: SlotLane,
    _usage: UsageLane,
    _finished: crate::plugin::hooks::Finished,
}

async fn lanes(script: Script, render: Render, calls: &Calls, cache: PlanUsageCache) -> Lanes {
    let now = NOW;
    let generation = cache
        .bind("account", Fake::with(Knobs::default(), []))
        .unwrap();
    let host = Arc::new(KernelHost::new());
    host.publish(Snapshot {
        clock: Arc::new(ShiftedClock::at(Timestamp::from_second(now).unwrap(), None)),
        usage_accounts: vec![AccountBasis {
            name: "account".into(),
            priced: true,
            yours: true,
            usage: Some(UsageAccount {
                name: "account".into(),
                yours: true,
                off: false,
                expired: false,
                unavailable: false,
            }),
        }],
        usage_cache: cache.clone(),
        ..Snapshot::default()
    });
    let body = "[capabilities]\nrequested = [\"usage\"]\n".to_owned()
        + &hooks::section("limits", "marks = [\"usage-changed\"]\n")
        + &crate::plugin::testing::hook_body("changed", USAGE_CHANGED, "");
    let source = (
        hooks::manifest_in("0.4.0", "context", &body),
        hooks::sections(script, render, calls.clone()),
    );
    let (registry, problems) = Registry::from_sources(vec![source], &PluginConfig::default());
    assert!(problems.is_empty(), "{problems:?}");
    let started = registry.start(&BTreeSet::new(), host.clone()).await;
    let slots = SlotLane::start(
        &started.hooks.sections,
        &started.hooks.plugins,
        BTreeSet::new(),
    );
    let (engine, finished) = Engine::new(started.hooks.table, started.hooks.plugins, Some(host));
    engine.set_lane(slots.signals().clone());
    let usage = UsageLane::start(engine, started.host.clone(), &cache);
    Lanes {
        cache,
        generation,
        host: started.host,
        slots,
        _usage: usage,
        _finished: finished,
    }
}

#[tokio::test]
async fn usage_hooks_and_renders_read_live_rows() {
    let calls = Calls::default();
    let (sent, mut heard) = mpsc::unbounded_channel();
    let script: Script = Arc::new(move |host, _, event| {
        sent.send((event, host.usage().accounts())).unwrap();
        Box::pin(async { Reply::None })
    });
    let render: Render = Arc::new(|host, _, _| {
        let rows = format!("{:?}", host.usage().accounts());
        Box::pin(async move { Ok(hooks::line(&rows)) })
    });
    let lanes = lanes(script, render, &calls, PlanUsageCache::default()).await;
    let (cache, generation) = (&lanes.cache, lanes.generation);
    let now = NOW;
    let (events, mut shown) = mpsc::channel(8);
    lanes
        .slots
        .show(vec!["context/limits".into()], Vec::new(), &events);
    within("initial usage render", shown.recv()).await.unwrap();
    let reading = |observed_at| {
        PlanUsage::new(
            None,
            vec![UsageWindow {
                key: "five_hour".into(),
                label: "5-hour".into(),
                duration_seconds: Some(18_000),
                scope: UsageScope::All,
                used_percent: Some(Percent::try_from(43.0).unwrap()),
                resets_at: Some(now + 3600),
                observed_at,
                source: UsageSource::UsageEndpoint,
            }],
        )
        .unwrap()
    };
    cache.observe("account", generation, Ok(reading(now)), now);
    let (event, rows) = within("usage hook", heard.recv()).await.unwrap();
    assert!(
        matches!(event, Event::Custom(custom) if custom.point == USAGE_CHANGED && custom.payload.is_empty())
    );
    assert_eq!(rows[0].windows[0].used_percent, Some(43.0));
    assert_eq!(rows[0].state, wisp_plugin_api::usage::UsageState::Ok);
    let rendered = within("changed usage render", shown.recv()).await.unwrap();
    assert!(serde_json::to_string(&rendered).unwrap().contains("43.0"));
    assert_eq!(calls.renders().len(), 2);
    let mut announced = comparable(rows);
    cache.observe("account", generation, Ok(reading(now + 1)), now + 1);
    assert!(!changed_rows(&mut announced, lanes.host.usage_accounts()));
    cache.rebind("account", Fake::with(Knobs::default(), []));
    let (_, rows) = within("reading withdrawn after replacement", heard.recv())
        .await
        .unwrap();
    assert_eq!(rows[0].state, UsageState::Unavailable);
}

#[tokio::test]
async fn a_usage_section_renders_again_once_its_observer_has_updated_it() {
    let calls = Calls::default();
    let gate = Arc::new(Semaphore::new(0));
    let observed = Arc::new(AtomicUsize::new(0));
    let (held, updated) = (gate.clone(), observed.clone());
    let script: Script = Arc::new(move |_, _, _| {
        let (gate, updated) = (held.clone(), updated.clone());
        Box::pin(async move {
            let _ = gate.acquire().await.map(|p| p.forget());
            updated.fetch_add(1, Ordering::SeqCst);
            Reply::None
        })
    });
    let render: Render = Arc::new(move |_, _, _| {
        let text = format!("heard {}", observed.load(Ordering::SeqCst));
        Box::pin(async move { Ok(hooks::line(&text)) })
    });
    let lanes = lanes(script, render, &calls, PlanUsageCache::default()).await;
    let (events, mut shown) = mpsc::channel(8);
    lanes
        .slots
        .show(vec!["context/limits".into()], Vec::new(), &events);
    let initial = within("initial render", shown.recv()).await.unwrap();
    assert!(serde_json::to_string(&initial).unwrap().contains("heard 0"));
    lanes.cache.observe(
        "account",
        lanes.generation,
        Ok(PlanUsage::new(None, vec![]).unwrap()),
        NOW,
    );
    within("pre-hook render", async {
        while calls.renders().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    gate.add_permits(1);
    let next = tokio::time::timeout(Duration::from_secs(2), shown.recv()).await;
    assert!(
        next.is_ok(),
        "usage hook completed without redrawing its marked section"
    );
    assert!(
        serde_json::to_string(&next.unwrap())
            .unwrap()
            .contains("heard 1")
    );
}

async fn shared_lanes(folder: &std::path::Path) -> (Lanes, mpsc::UnboundedReceiver<UsageState>) {
    let (sent, heard) = mpsc::unbounded_channel();
    let script: Script = Arc::new(move |host, _, _| {
        sent.send(host.usage().accounts()[0].state).unwrap();
        Box::pin(async { Reply::None })
    });
    let lanes = lanes(
        script,
        hooks::views(),
        &Calls::default(),
        PlanUsageCache::shared(folder.to_path_buf()),
    )
    .await;
    (lanes, heard)
}

async fn write_shared_reading(cache: &PlanUsageCache) {
    let clock = Arc::new(ShiftedClock::at(Timestamp::from_second(NOW).unwrap(), None));
    let provider = Fake::with(
        Knobs {
            billing: Some(wisp_protocol::Billing::AnthropicPlan),
            plan_usage: Some(PlanUsage::new(None, vec![]).unwrap()),
            ..Knobs::default()
        },
        [],
    );
    assert!(
        cache
            .lookup("account", provider, clock, false)
            .await
            .unwrap()
            .snapshot
            .is_some()
    );
}

fn import_state(host: &Arc<KernelHost>) -> UsageState {
    use crate::plugin::caller::{Caller, Render};
    use crate::plugin::host::PluginHost;
    use wisp_plugin_api::manifest::Capability;
    use wisp_plugin_api::usage::Usage;
    let plugin =
        PluginHost::new("context", "0.4.0", &[], host.clone()).capabilities(&[Capability::Usage]);
    Caller::rendering(Render::Slot).sync_scope(|| plugin.accounts())[0].state
}

#[tokio::test]
async fn usage_import_reads_memory_and_the_lane_adopts_disk_once() {
    for (adopt_before_import, adopt_before_lane) in [(false, false), (true, false), (false, true)] {
        let folder = tempfile::tempdir().unwrap();
        let (lanes, mut heard) = shared_lanes(folder.path()).await;
        let writer = PlanUsageCache::shared(folder.path().to_path_buf());
        write_shared_reading(&writer).await;
        let adopt = || {
            assert!(
                lanes
                    .cache
                    .state("account", NOW)
                    .unwrap()
                    .snapshot
                    .is_some()
            );
        };
        if adopt_before_import {
            adopt();
        }
        let first = if adopt_before_import {
            UsageState::Ok
        } else {
            UsageState::Unavailable
        };
        assert_eq!(import_state(&lanes.host), first);
        if adopt_before_lane {
            adopt();
        }
        assert_eq!(
            within("disk reading adopted", heard.recv()).await,
            Some(UsageState::Ok)
        );
        let mut announced = comparable(lanes.host.usage_accounts());
        assert_eq!(import_state(&lanes.host), UsageState::Ok);
        assert!(!changed_rows(&mut announced, lanes.host.usage_accounts()));
        lanes.cache.invalidate("account");
        assert_eq!(
            within("reading withdrawn", heard.recv()).await,
            Some(UsageState::Unavailable)
        );
    }
}

#[tokio::test]
async fn a_busy_shared_lookup_is_unavailable_until_the_lane_adopts_the_reading() {
    let folder = tempfile::tempdir().unwrap();
    let writer = PlanUsageCache::shared(folder.path().to_path_buf());
    let (lanes, mut heard) = shared_lanes(folder.path()).await;
    let claim = std::fs::File::create(folder.path().join("account.lock")).unwrap();
    crate::file_lock::try_lock(&claim).unwrap();
    let clock = Arc::new(ShiftedClock::at(Timestamp::from_second(NOW).unwrap(), None));
    let provider = Fake::with(
        Knobs {
            billing: Some(wisp_protocol::Billing::AnthropicPlan),
            ..Knobs::default()
        },
        [],
    );
    lanes.cache.hold("section");
    let state = lanes
        .cache
        .lookup("account", provider.clone(), clock, false)
        .await
        .unwrap();
    assert!(!state.loading);
    assert_eq!(provider.plan_usage_calls(), 0);
    assert_eq!(import_state(&lanes.host), UsageState::Unavailable);
    drop(claim);
    write_shared_reading(&writer).await;
    import_state(&lanes.host);
    within("shared reading adopted", async {
        while let Some(state) = heard.recv().await {
            if state == UsageState::Ok {
                return;
            }
        }
        panic!("usage lane ended before adopting the shared reading");
    })
    .await;
    assert_eq!(import_state(&lanes.host), UsageState::Ok);
}

#[tokio::test]
async fn a_spend_demand_reads_and_marks_the_ledger_once_without_panel_reads() {
    use crate::clock::Clock;
    use crate::plugin::caller::{Caller, Render as CallerRender};
    use crate::plugin::host::PluginHost;
    use crate::session::JsonlStore;
    use crate::spend::tests::{append, cost};
    use wisp_plugin_api::manifest::Capability;
    use wisp_plugin_api::usage::Usage;
    use wisp_protocol::Billing;

    let (sent, mut heard) = mpsc::unbounded_channel();
    let script: Script = Arc::new(move |_, _, _| {
        sent.send(()).unwrap();
        Box::pin(async { Reply::None })
    });
    let calls = Calls::default();
    let lane = lanes(script, hooks::views(), &calls, PlanUsageCache::default()).await;
    let dir = crate::test_guard::dir();
    let sessions = dir.path().join("sessions");
    let mut store = JsonlStore::open(&sessions).unwrap();
    let clock = Arc::new(ShiftedClock::at(
        Timestamp::from_second(NOW).unwrap(),
        Some(jiff::tz::TimeZone::UTC),
    ));
    let today = clock.now().to_zoned(jiff::tz::TimeZone::UTC).date();
    let write =
        |store: &mut JsonlStore, usd| append(store, today, "account", cost(usd, Billing::Metered));
    write(&mut store, 1.0);
    lane.host.publish(Snapshot {
        clock: clock.clone(),
        spend_inputs: (Some(sessions), Default::default()),
        root_spend: Some(Default::default()),
        ..lane.host.snapshot()
    });
    let plugin = PluginHost::new("context", "0.4.0", &[], lane.host.clone())
        .capabilities(&[Capability::Usage]);
    let spend = || Caller::rendering(CallerRender::Slot).sync_scope(|| plugin.spend().unwrap());
    let accounts = || {
        Caller::rendering(CallerRender::Slot).sync_scope(|| plugin.accounts());
    };
    let wait = |passes| {
        within(
            "completed usage demand",
            lane.host.usage_done.acquire_many(passes),
        )
    };
    let reading = UsageWindow {
        key: "five_hour".into(),
        label: "5-hour".into(),
        duration_seconds: Some(18_000),
        scope: UsageScope::All,
        used_percent: Some(Percent::try_from(42.0).unwrap()),
        resets_at: Some(NOW + 3_600),
        observed_at: NOW,
        source: UsageSource::UsageEndpoint,
    };
    lane.cache.observe(
        "account",
        lane.generation,
        Ok(PlanUsage::new(None, vec![reading]).unwrap()),
        NOW,
    );
    within("reading mark", heard.recv()).await.unwrap();
    assert_eq!(lane.host.usage_accounts()[0].state, UsageState::Ok);
    let held = lane.host.usage_gate.lock().await;
    assert!(spend().ledger.is_none());
    within("first spend demand taken", async {
        while lane.host.spend_asked.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(spend().ledger.is_none());
    accounts();
    assert!(spend().ledger.is_none());
    drop(held);
    within("spend mark", heard.recv()).await.unwrap();
    wait(2).await.unwrap().forget();
    assert_eq!(clock.zone_reads(), 2);
    assert!(heard.try_recv().is_err());
    assert_eq!(spend().ledger.unwrap().window.micros, 1_000_000);
    wait(1).await.unwrap().forget();
    assert_eq!(clock.zone_reads(), 3);
    assert!(heard.try_recv().is_err());
    write(&mut store, 2.0);
    clock.advance(jiff::SignedDuration::from_secs(901));
    assert_eq!(lane.host.usage_accounts()[0].state, UsageState::Stale);
    accounts();
    wait(1).await.unwrap().forget();
    assert_eq!(clock.zone_reads(), 3);
    assert!(heard.try_recv().is_err());
    assert_eq!(spend().ledger.unwrap().window.micros, 1_000_000);
    accounts();
    within("combined spend mark", heard.recv()).await.unwrap();
    wait(1).await.unwrap().forget();
    assert_eq!(clock.zone_reads(), 4);
    assert!(heard.try_recv().is_err());
    assert_eq!(spend().ledger.unwrap().window.micros, 3_000_000);
    within("last spend demand read", async {
        while clock.zone_reads() < 5 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(clock.zone_reads(), 5);
    assert!(heard.try_recv().is_err());
}
