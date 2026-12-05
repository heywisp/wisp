use super::*;
use wisp_protocol::CacheEffect;
use wisp_protocol::settings::{SettingChange, SettingValue, TtlPicks};

use crate::agent::testing::{flag, restamp, set_logged_cache_ttl, writable_settings_host};
use crate::provider::anthropic::{prefix_bytes, wire_print};

const IDLE: Duration = Duration::from_secs(56 * 60);

fn marked() -> Setup {
    Setup {
        digests: true,
        ..Setup::default()
    }
}

fn kept_warm(name: &str, task: &str) -> SpawnRequest {
    SpawnRequest {
        keep_warm: true,
        ..spawn_request(name, task)
    }
}

fn reports() -> Vec<Step> {
    vec![
        uses(&[report_call("r1", "Done")]),
        done("bye"),
        done("warm"),
    ]
}

fn refresh_records(run: &Run, path: &str) -> Vec<wisp_protocol::RefreshOutcome> {
    pick!(run.records(path), LogEvent::CacheRefresh { outcome, .. } => outcome)
}

async fn idle_children(run: &mut Run, paths: &[&str]) {
    for path in paths {
        assert!(matches!(
            run.child_ended(path).await,
            TurnOutcome::Completed { .. }
        ));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
}

#[tokio::test(start_paused = true)]
async fn only_a_child_spawned_with_keep_warm_is_refreshed() {
    let mut run = start(
        "warm-marked",
        Setup {
            presets: presets(
                "[agents.presets.short]\ndescription = \"Short checks\"\ncache_ttl = \"5m\"\n",
            ),
            ..marked()
        },
        vec![
            ("/a", reports()),
            ("/b", reports()),
            ("/", vec![done("noted"), done("noted"), done("noted")]),
        ],
    )
    .await;
    let request = run
        .spawn(SpawnRequest {
            preset: Some("short".into()),
            ..kept_warm("a", "Look.")
        })
        .await;
    let spawned = run
        .until(
            "a's spawn",
            |e| matches!(e, AgentEvent::AgentSpawned { request: Some(r), .. } if *r == request),
        )
        .await;
    let AgentEvent::AgentSpawned { config, .. } = spawned else {
        unreachable!()
    };
    assert!(config.keep_warm);
    run.spawn(SpawnRequest {
        preset: Some("short".into()),
        ..spawn_request("b", "Look too.")
    })
    .await;
    idle_children(&mut run, &["/a", "/b"]).await;
    let ttl = |child: &str| run.requests(child)[0].session.cache_ttl;
    assert_eq!(ttl("/a"), CacheTtl::OneHour);
    assert_eq!(ttl("/b"), CacheTtl::FiveMinutes);
    run.send(ClientCommand::GetReady { on: true }).await;
    run.until("ready before refreshing", |event| {
        matches!(
            event,
            AgentEvent::Restart {
                state: wisp_protocol::RestartState::Ready,
                ..
            }
        )
    })
    .await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    assert_eq!(refreshes(&run, "/b"), 0);
    assert_eq!(refreshes(&run, "/"), 0, "main is off by default");
    let run = run.quit().await;
    assert_eq!(refresh_records(&run, "/a").len(), 1);
    assert!(refresh_records(&run, "/b").is_empty());
    let spawned: Vec<bool> = pick!(
        run.records("/"),
        LogEvent::AgentSpawned { config, .. } => config.keep_warm
    );
    assert_eq!(spawned, [true, false]);
}

const REMINDER: &str = "Children idle and still kept warm: ";

fn ticking(warm_refreshes: u32) -> Setup {
    Setup {
        clock: Some(Arc::new(ShiftedClock::paused(
            "2026-10-28T06:00:00Z".parse().unwrap(),
            None,
        ))),
        ..limit(warm_refreshes)
    }
}

#[tokio::test(start_paused = true)]
async fn a_parent_reads_once_after_a_refresh_which_idle_children_it_still_keeps_warm() {
    let mut run = start(
        "warm-reminder",
        ticking(2),
        vec![
            ("/a", reports()),
            ("/b", reports()),
            ("/", (0..5).map(|_| done("noted")).collect()),
        ],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    run.spawn(spawn_request("b", "Look too.")).await;
    idle_children(&mut run, &["/a", "/b"]).await;
    let reported = run.requests("/").len();
    for _ in 0..reported {
        run.root_ended().await;
    }
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    for text in ["hello", "again"] {
        run.say(text).await;
        run.root_ended().await;
    }
    let run = run.quit().await;
    let requests = run.requests("/");
    for pair in requests.windows(2) {
        grows_from(&pair[1], &pair[0], "main");
    }
    let reminders = |request: &Sent| request.all_text().matches(REMINDER).count();
    assert!(reported > 0);
    assert!(requests[..reported].iter().all(|r| reminders(r) == 0));
    let [hello, again] = &requests[reported..] else {
        panic!("{} requests after the reports", requests.len() - reported)
    };
    let opened = hello.last_user_texts().concat();
    assert!(
        opened.contains(&format!("{REMINDER}/a for 56m05s.")),
        "{opened}"
    );
    assert!(!hello.all_text().contains("/b for"));
    assert_eq!(reminders(hello), 1);
    assert_eq!(reminders(again), 1);
    assert!(!again.last_user_texts().concat().contains(REMINDER));
}

#[tokio::test(start_paused = true)]
async fn a_refreshed_child_is_not_named_beside_its_next_report() {
    let mut run = start(
        "warm-report-unnamed",
        ticking(2),
        vec![
            (
                "/a",
                vec![
                    uses(&[report_call("r1", "Done")]),
                    done("warm"),
                    uses(&[report_call("r2", "Done again")]),
                    done("bye"),
                ],
            ),
            ("/", vec![done("noted"), done("noted"), done("noted")]),
        ],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    run.root_ended().await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    let arming = pause_at("/a", "arming");
    run.send(super::resume::child_send("/a", "you-1", "Once more."))
        .await;
    within("the arming pause", arming.wait()).await;
    run.root_ended().await;
    within("the arming pause", arming.wait()).await;
    let run = run.quit().await;
    let requests = run.requests("/");
    let opened = requests.last().unwrap().last_user_texts().concat();
    assert!(opened.contains("Done again"), "{opened}");
    assert!(!opened.contains(REMINDER), "{opened}");
}

#[tokio::test(start_paused = true)]
async fn an_ended_or_stopped_idle_child_is_never_refreshed() {
    for stop in [
        ClientCommand::EndAgent { agent: path("/a") },
        ClientCommand::Child {
            agent: path("/a"),
            command: Box::new(ClientCommand::Cancel),
        },
    ] {
        let mut run = start(
            "warm-ended",
            marked(),
            vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
        )
        .await;
        run.spawn(kept_warm("a", "Look.")).await;
        idle_children(&mut run, &["/a"]).await;
        run.send(stop.clone()).await;
        tokio::time::sleep(IDLE).await;
        assert_eq!(refreshes(&run, "/a"), 0, "{stop:?}");
        let run = run.quit().await;
        assert!(refresh_records(&run, "/a").is_empty(), "{stop:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_main_session_is_refreshed_when_keep_warm_is_on() {
    let setup = Setup {
        keep_warm_main: true,
        ..marked()
    };
    let mut run = start(
        "warm-main",
        setup,
        vec![("/", vec![done("hi"), done("warm")])],
    )
    .await;
    run.say("hello").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Completed { .. }
    ));
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/"), 1);
    let run = run.quit().await;
    assert_eq!(refresh_records(&run, "/").len(), 1);
    main_spend_follows_each_cost(&run);
}

fn main_ttl(run: &Run) -> CacheTtl {
    run.requests("/").last().unwrap().session.cache_ttl
}

#[tokio::test(start_paused = true)]
async fn a_marked_main_session_runs_at_1h_under_a_5m_setting() {
    use CacheTtl::{FiveMinutes, OneHour};

    let setup = |keep_warm_main| Setup {
        keep_warm_main,
        root_ttl: Some(FiveMinutes),
        prints: Some(Prints::Real),
        ..marked()
    };
    let mut run = start(
        "warm-main-5m",
        setup(true),
        vec![("/", vec![done("hi"), done("warm")])],
    )
    .await;
    run.say("hello").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Completed { .. }
    ));
    tokio::time::sleep(IDLE).await;
    assert_eq!(main_ttl(&run), OneHour);
    assert_eq!(refreshes(&run, "/"), 1);
    assert_eq!(described_ttl(&mut run).await, Some(TtlPicks::Held));
    let records = run.records("/");
    assert_eq!(
        pick!(&records, LogEvent::SessionStarted { cache_ttl, cache_ttl_setting, .. } => (*cache_ttl, *cache_ttl_setting)),
        [(OneHour, Some(FiveMinutes))]
    );
    assert_eq!(
        pick!(&records, LogEvent::TurnStarted { cache_ttl, cache_ttl_setting, .. } => (*cache_ttl, *cache_ttl_setting)),
        [(Some(OneHour), Some(FiveMinutes))]
    );

    let old = run.quit().await;
    let mut back = super::resume::resume(old, setup(false), vec![("/", vec![done("back")])]).await;
    assert_eq!(described_ttl(&mut back.run).await, Some(TtlPicks::Kept));
    back.run.say("again").await;
    back.run.root_ended().await;
    assert_eq!(main_ttl(&back.run), FiveMinutes);
    assert_eq!(
        described_ttl(&mut back.run).await,
        Some(TtlPicks::RebuildsAt(OneHour))
    );
    let requests = back.run.requests("/");
    let resumed = requests.last().unwrap();
    assert_eq!(
        resumed.body()["cache_control"],
        json!({"type": "ephemeral"})
    );
    crate::test_guard::prefix::assert_prefix_stable(&[requests[0].body(), resumed.body()], None);
    let reads = pick!(back.run.records("/"), LogEvent::StepEnded { usage, .. } => usage.map(|u| u.cache_read_input_tokens));
    assert_eq!(reads.last(), Some(&Some(PREFIX_TOKENS)));
    assert!(
        !back
            .run
            .seen
            .iter()
            .any(|e| matches!(e, AgentEvent::CacheMiss { .. }))
    );

    let old = back.run.quit().await;
    let mut back =
        super::resume::resume(old, setup(true), vec![("/", vec![done("warm again")])]).await;
    back.run.say("one more").await;
    back.run.root_ended().await;
    assert_eq!(main_ttl(&back.run), OneHour);

    let old = back.run.quit().await;
    let mut back =
        super::resume::resume(old, setup(false), vec![("/", vec![done("unmarked")])]).await;
    let AgentEvent::SettingsChanged { cache, changes, .. } =
        set_main_ttl(&mut back.run, OneHour).await
    else {
        panic!("not a settings change");
    };
    assert_eq!(
        (cache, changes[0].next_cache_ttl),
        (CacheEffect::Kept, Some(OneHour))
    );
    back.run.say("now at 1h").await;
    back.run.root_ended().await;
    let requests = back.run.requests("/");
    assert_eq!(
        requests.last().unwrap().body()["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert!(
        !back
            .run
            .seen
            .iter()
            .any(|e| matches!(e, AgentEvent::CacheMiss { .. }))
    );
    back.run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn an_unmarked_resume_lists_the_childs_inherited_lifetime_not_the_mains() {
    use CacheTtl::{FiveMinutes, OneHour};

    use super::endpoints::spawned_entry;
    use super::resume::{entry, list, resume};

    let setup = |keep_warm_main| Setup {
        keep_warm_main,
        root_ttl: Some(FiveMinutes),
        ..marked()
    };
    let mut run = start(
        "warm-child-ttl",
        setup(true),
        vec![
            ("/worker", reports()),
            ("/", vec![done("hello"), done("noted")]),
        ],
    )
    .await;
    run.say("hello").await;
    run.root_ended().await;
    run.spawn(spawn_request("worker", "Look.")).await;
    run.child_ended("/worker").await;
    run.root_ended().await;
    assert_eq!(spawned_entry(&run, "/worker").cache_ttl, Some(OneHour));
    assert_eq!(run.requests("/worker")[0].session.cache_ttl, OneHour);

    let mut run = resume(run.quit().await, setup(false), vec![]).await.run;
    let agents = list(&mut run).await;
    assert_eq!(entry(&agents, "/worker").cache_ttl, Some(OneHour));
    let (_, _, now) = run.describe().await;
    assert_eq!(now.cache_ttl, FiveMinutes);
    run.quit().await;
}

async fn described_ttl(run: &mut Run) -> Option<TtlPicks> {
    let request = run.request();
    run.send(ClientCommand::DescribeSettings { request }).await;
    let AgentEvent::SettingsSnapshot(snapshot) = run
        .until(
            "the cache lifetime picks",
            |e| matches!(e, AgentEvent::SettingsSnapshot(s) if s.answers == request),
        )
        .await
    else {
        panic!("not a settings snapshot");
    };
    snapshot.context.cache_ttl
}

async fn set_main_ttl(run: &mut Run, ttl: CacheTtl) -> AgentEvent {
    let change =
        SettingChange::named("cache_ttl", SettingValue::Text(ttl.as_str().into())).unwrap();
    change_main_ttl(run, change, false).await
}

async fn change_main_ttl(run: &mut Run, change: SettingChange, save: bool) -> AgentEvent {
    let request = run.request();
    run.send(ClientCommand::ChangeSettings {
        request,
        changes: vec![change],
        save,
    })
    .await;
    run.until(
        "the cache_ttl change",
        |e| matches!(e, AgentEvent::SettingsChanged { answers: Some(r), .. } if *r == request),
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn a_cache_ttl_set_under_keep_warm_is_what_an_unmarked_resume_runs_at() {
    use CacheTtl::{FiveMinutes, OneHour};
    use wisp_protocol::settings::{
        HELD_BY_KEEP_WARM, Layer, Overridden, OverrideScope, SettingTarget, site_path,
    };

    for (setting, next, apply, expected) in [
        (OneHour, FiveMinutes, true, FiveMinutes),
        (OneHour, FiveMinutes, false, FiveMinutes),
        (FiveMinutes, OneHour, true, OneHour),
        (FiveMinutes, OneHour, false, OneHour),
    ] {
        let setup = Setup {
            keep_warm_main: true,
            root_ttl: Some(setting),
            prints: apply.then_some(Prints::Real),
            ..marked()
        };
        let mut replies = vec![done("hi"), done("again")];
        if apply {
            replies.push(done("warm"));
        }
        let mut run = start("warm-main-set", setup, vec![("/", replies)]).await;
        run.say("hello").await;
        run.root_ended().await;
        assert_eq!(main_ttl(&run), OneHour);
        let AgentEvent::SettingsChanged { cache, changes, .. } = set_main_ttl(&mut run, next).await
        else {
            panic!("not a settings change");
        };
        assert_eq!(cache, CacheEffect::Kept);
        assert_eq!(changes[0].cache, Some(CacheEffect::Kept));
        assert_eq!(changes[0].next_cache_ttl, Some(OneHour));
        let note: &[_] = if next == FiveMinutes {
            &[HELD_BY_KEEP_WARM]
        } else {
            &[]
        };
        assert_eq!(changes[0].warnings, note);
        let (_, _, now) = run.describe().await;
        assert_eq!((now.cache_ttl, now.next), (OneHour, None));
        if apply {
            run.say("again").await;
            run.root_ended().await;
            tokio::time::sleep(IDLE).await;
            assert_eq!(refreshes(&run, "/"), 1);
            let requests = run.requests("/");
            let [_, turn, refresh] = requests.as_slice() else {
                panic!("expected two turns and a refresh");
            };
            let marker = json!({"type": "ephemeral", "ttl": "1h"});
            for body in [turn.body(), refresh.body()] {
                assert_eq!(body["cache_control"], marker);
                assert_eq!(body["system"][0]["cache_control"], marker);
                assert!(
                    body["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .all(|tool| tool.get("cache_control").is_none())
                );
            }
            assert_eq!(
                prefix_bytes(&turn.request()).unwrap(),
                prefix_bytes(&refresh.request()).unwrap()
            );
            let turn = wire_print(&turn.request()).unwrap();
            let refresh = wire_print(&refresh.request()).unwrap();
            assert!(!turn.messages.is_empty());
            assert_eq!(refresh.messages, turn.messages);
        }
        assert_eq!(main_ttl(&run), OneHour);
        let old = run.quit().await;
        let mut back = super::resume::resume(old, marked(), vec![("/", vec![done("back")])]).await;
        back.run.say("back").await;
        back.run.root_ended().await;
        assert_eq!(
            main_ttl(&back.run),
            expected,
            "{setting:?} → {next:?}, applied={apply}"
        );
        back.run.quit().await;
    }

    let setup = Setup {
        keep_warm_main: true,
        root_ttl: Some(OneHour),
        flags: vec![flag("cache_ttl", "1h")],
        ..marked()
    };
    let mut root = rooted("warm-main-beaten-save", setup, Vec::new()).await;
    root.agent = root.agent.with_settings_host(writable_settings_host());
    let mut run = serve(root);
    let change = SettingChange {
        target: SettingTarget::Path(site_path("cache_ttl").unwrap()),
        value: Some(SettingValue::Text("5m".into())),
    };
    let AgentEvent::SettingsChanged { changes, .. } = change_main_ttl(&mut run, change, true).await
    else {
        panic!("not a settings change");
    };
    assert!(changes[0].saved.is_some());
    assert_eq!(
        changes[0].overridden,
        Some(Overridden {
            by: Layer::Flag,
            scope: OverrideScope::ThisSession
        })
    );
    assert!(
        !changes[0]
            .warnings
            .iter()
            .any(|warning| warning == HELD_BY_KEEP_WARM),
        "beaten save warnings: {:?}",
        changes[0].warnings
    );
    run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_a_resume_without_keep_warm_runs_at_the_setting() {
    use CacheTtl::{FiveMinutes, OneHour};

    let setup = Setup {
        keep_warm_main: true,
        root_ttl: Some(FiveMinutes),
        ..marked()
    };
    let mut run = start(
        "warm-main-retry",
        setup,
        vec![("/", vec![crate::test_guard::server_error_step()])],
    )
    .await;
    run.say("hello").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Error { offer: Some(_), .. }
    ));
    assert_eq!(main_ttl(&run), OneHour);
    set_main_ttl(&mut run, OneHour).await;
    let old = run.quit().await;
    let mut back = super::resume::resume(
        old,
        marked(),
        vec![("/", vec![done("retried"), done("back")])],
    )
    .await;
    let request = back.run.request();
    back.run
        .send(ClientCommand::Retry {
            turn: 1,
            endpoint: None,
            request,
        })
        .await;
    assert!(matches!(
        back.run.root_ended().await,
        TurnOutcome::Completed { .. }
    ));
    assert_eq!(main_ttl(&back.run), FiveMinutes);
    assert_eq!(
        pick!(back.run.records("/"), LogEvent::TurnStarted { retry_of: Some(1), cache_ttl, cache_ttl_setting, .. } => (cache_ttl, cache_ttl_setting)),
        [(Some(FiveMinutes), None)]
    );
    back.run.say("back").await;
    back.run.root_ended().await;
    assert_eq!(main_ttl(&back.run), OneHour);
    back.run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn a_cache_ttl_flag_keeps_the_cache_unless_it_changes_the_sent_ttl() {
    use CacheTtl::{FiveMinutes, OneHour};

    let clock = ticking(8).clock;
    let kept = "From your next message: cache TTL 1h (cache kept).";
    let lifted = "From your next message: cache TTL 1h.";
    let held = "From your next message: cache TTL 5m (1h while keep-warm is on).";
    for (name, setting, first_marked, resumed_marked, warm, cold, expected) in [
        (
            "warm-flag-held",
            FiveMinutes,
            true,
            true,
            kept,
            lifted,
            None,
        ),
        (
            "warm-flag-last",
            FiveMinutes,
            true,
            false,
            kept,
            lifted,
            None,
        ),
        (
            "warm-flag-lift",
            FiveMinutes,
            false,
            false,
            lifted,
            lifted,
            Some("resume"),
        ),
        (
            "warm-flag-hold-lift",
            FiveMinutes,
            false,
            true,
            lifted,
            lifted,
            Some("cache_ttl_change"),
        ),
        ("warm-flag-held-five", OneHour, true, true, held, held, None),
        (
            "warm-flag-shorter",
            OneHour,
            false,
            false,
            "From your next message: cache TTL 5m (cache kept).",
            "From your next message: cache TTL 5m.",
            None,
        ),
        (
            "warm-flag-held-first-resume",
            OneHour,
            false,
            true,
            held,
            held,
            None,
        ),
    ] {
        let setup = |keep_warm_main, flags| Setup {
            keep_warm_main,
            flags,
            root_ttl: Some(setting),
            clock: clock.clone(),
            ..marked()
        };
        let flags = |ttl: CacheTtl| vec![flag("cache_ttl", ttl.as_str())];
        let other = if setting == FiveMinutes {
            OneHour
        } else {
            FiveMinutes
        };
        let mut run = start(
            name,
            setup(first_marked, Vec::new()),
            vec![("/", vec![cacheable_reply("hi")])],
        )
        .await;
        run.say("hello").await;
        run.root_ended().await;
        let old = run.quit().await;
        let back =
            super::resume::resume(old, setup(resumed_marked, flags(other)), Vec::new()).await;
        let notice = back.notice.as_deref().unwrap();
        assert!(notice.ends_with(warm), "{name}: {notice}");
        let old = back.run.quit().await;
        let back =
            super::resume::resume(old, setup(resumed_marked, flags(setting)), Vec::new()).await;
        let notice = back.notice.as_deref().unwrap();
        assert!(!notice.contains("cache TTL"), "{name}: {notice}");
        let old = back.run.quit().await;
        tokio::time::sleep(Duration::from_secs(61 * 60)).await;
        let mut back = super::resume::resume(
            old,
            setup(resumed_marked, flags(other)),
            vec![("/", vec![done("back")])],
        )
        .await;
        let notice = back.notice.as_deref().unwrap();
        assert!(notice.ends_with(cold), "{name}: {notice}");
        back.run.say("after an hour").await;
        back.run.root_ended().await;
        if let Some(expected) = expected {
            let causes: Vec<_> =
                pick!(&back.run.seen, AgentEvent::CacheMiss { cause, .. } => cause.clone());
            assert!(
                matches!(causes.as_slice(), [Some(wisp_protocol::MissCause::Expected { reason })] if reason == expected),
                "{name}: expected {expected}, got {causes:?}"
            );
        } else {
            assert_main_cache_expired(&back.run);
        }
        back.run.quit().await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unmarked_main_session_keeps_its_5m_until_a_resume_marks_it() {
    let timed = ticking(8);
    let setup = |keep_warm_main| Setup {
        keep_warm_main,
        root_ttl: Some(CacheTtl::FiveMinutes),
        clock: timed.clock.clone(),
        ..marked()
    };
    let mut run = start(
        "warm-main-resume",
        setup(false),
        vec![("/", vec![cacheable_reply("hi")])],
    )
    .await;
    run.say("hello").await;
    run.root_ended().await;
    assert_eq!(main_ttl(&run), CacheTtl::FiveMinutes);
    let old = run.quit().await;
    let cached = cacheable_reply("again");
    let mut back = super::resume::resume(old, setup(true), vec![("/", vec![cached])]).await;
    let notice = back.notice.as_deref().unwrap();
    assert!(
        notice.contains("The cache lifetime changed; your next message rewrites about "),
        "{notice}"
    );
    back.run.say("once more").await;
    back.run.root_ended().await;
    assert_eq!(main_ttl(&back.run), CacheTtl::OneHour);
    let causes: Vec<_> =
        pick!(&back.run.seen, AgentEvent::CacheMiss { cause, .. } => cause.clone());
    assert!(
        matches!(causes.as_slice(), [Some(wisp_protocol::MissCause::Expected { reason })] if reason == "cache_ttl_change"),
        "{causes:?}"
    );

    let requests = back.run.requests("/");
    let [before, after] = requests.as_slice() else {
        panic!("expected two requests across the TTL lift");
    };
    assert_eq!(
        prefix_bytes(&before.request()).unwrap(),
        prefix_bytes(&after.request()).unwrap()
    );
    let body = after.body();
    assert!(["system", "tools"].iter().any(|field| {
        body[*field]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b["cache_control"]["ttl"] == "1h"))
    }));
    let earlier = wire_print(&before.request()).unwrap();
    let later = wire_print(&after.request()).unwrap();
    assert!(!earlier.messages.is_empty());
    assert!(later.messages.starts_with(&earlier.messages));

    let old = back.run.quit().await;
    set_logged_cache_ttl(&old.store, &session_name("/"), CacheTtl::FiveMinutes);
    tokio::time::sleep(Duration::from_secs(61 * 60)).await;
    let mut back = super::resume::resume(old, setup(true), vec![("/", vec![done("back")])]).await;
    back.run.say("after an hour").await;
    back.run.root_ended().await;
    assert_main_cache_expired(&back.run);
    back.run.quit().await;
}

fn cacheable_reply(text: &'static str) -> Step {
    Step::from(restamp(done(text).script, |usage, _| {
        usage.cache_creation_input_tokens = PREFIX_TOKENS;
    }))
}

fn assert_main_cache_expired(run: &Run) {
    let misses: Vec<_> = pick!(&run.seen, AgentEvent::CacheMiss { cause, .. } => cause.clone());
    assert!(
        matches!(
            misses.as_slice(),
            [Some(wisp_protocol::MissCause::TtlExpired { .. })]
        ),
        "{misses:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_resumed_ttl_lift_reports_the_actual_expiry() {
    let clock = ticking(8).clock;
    let setup = || Setup {
        root_ttl: Some(CacheTtl::FiveMinutes),
        clock: clock.clone(),
        ..marked()
    };
    let mut run = start(
        "cancel-ttl-lift",
        setup(),
        vec![("/", vec![cacheable_reply("first"), refused_request()])],
    )
    .await;
    run.say("hello").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Completed { .. }
    ));
    assert_eq!(main_ttl(&run), CacheTtl::FiveMinutes);
    set_main_ttl(&mut run, CacheTtl::OneHour).await;
    run.say("refused").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Error {
            kind: ErrorKind::InvalidRequest,
            ..
        }
    ));
    assert_eq!(main_ttl(&run), CacheTtl::OneHour);
    let old = run.quit().await;
    tokio::time::sleep(Duration::from_secs(61 * 60)).await;
    let mut back = super::resume::resume(old, setup(), vec![("/", vec![done("back")])]).await;
    set_main_ttl(&mut back.run, CacheTtl::FiveMinutes).await;
    back.run.say("after an hour").await;
    back.run.root_ended().await;
    assert_eq!(main_ttl(&back.run), CacheTtl::FiveMinutes);
    assert_main_cache_expired(&back.run);
    back.run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn a_child_spawned_with_keep_warm_resumes_marked() {
    let mut run = start(
        "warm-resume",
        marked(),
        vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    let old = run.quit().await;
    let mut back = super::resume::resume(
        old,
        marked(),
        vec![
            ("/a", vec![done("again"), done("warm")]),
            ("/", vec![done("noted")]),
        ],
    )
    .await;
    back.run
        .send(ClientCommand::Child {
            agent: path("/a"),
            command: Box::new(ClientCommand::send("c1", "once more")),
        })
        .await;
    assert!(matches!(
        back.run.child_ended("/a").await,
        TurnOutcome::Completed { .. }
    ));
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&back.run, "/a"), 1);
    back.run.quit().await;
}

fn warm_changes(run: &Run, agent: &str) -> Vec<(u32, u32, bool)> {
    run.seen
        .iter()
        .filter_map(|e| match e {
            AgentEvent::KeepWarmChanged {
                agent: a,
                keep_warm,
            } if *a == path(agent) => {
                Some((keep_warm.refreshes, keep_warm.limit, keep_warm.paused))
            }
            _ => None,
        })
        .collect()
}

fn limit(warm_refreshes: u32) -> Setup {
    Setup {
        limits: Limits {
            warm_refreshes,
            ..Limits::default()
        },
        prints: Some(Prints::Real),
        ..marked()
    }
}

async fn listed(run: &mut Run, agent: &str) -> Option<wisp_protocol::KeepWarm> {
    let request = run.request();
    run.send(ClientCommand::ListAgents { request }).await;
    let event = run
        .until(
            "the list",
            |e| matches!(e, AgentEvent::AgentsSnapshot { request: Some(r), .. } if *r == request),
        )
        .await;
    let AgentEvent::AgentsSnapshot { agents, .. } = event else {
        unreachable!()
    };
    agents
        .into_iter()
        .find(|a| a.path == path(agent))
        .and_then(|a| a.keep_warm)
}

#[tokio::test(start_paused = true)]
async fn a_spawn_marks_its_entry_and_each_refresh_and_pause_is_announced() {
    let mut run = start(
        "warm-announced",
        limit(2),
        vec![
            (
                "/a",
                vec![
                    uses(&[report_call("r1", "Done")]),
                    done("bye"),
                    done("warm"),
                    done("warm"),
                ],
            ),
            ("/b", reports()),
            ("/", vec![done("noted"), done("noted"), done("noted")]),
        ],
    )
    .await;
    let request = run.spawn(kept_warm("a", "Look.")).await;
    let spawned = run
        .until(
            "a's spawn",
            |e| matches!(e, AgentEvent::AgentSpawned { request: Some(r), .. } if *r == request),
        )
        .await;
    let AgentEvent::AgentSpawned { agent, .. } = spawned else {
        unreachable!()
    };
    let fresh = wisp_protocol::KeepWarm {
        refreshes: 0,
        limit: 2,
        paused: false,
    };
    assert_eq!(agent.keep_warm, Some(fresh));
    run.spawn(spawn_request("b", "Look too.")).await;
    idle_children(&mut run, &["/a", "/b"]).await;
    assert_eq!(listed(&mut run, "/a").await, Some(fresh));
    assert_eq!(listed(&mut run, "/b").await, None);
    tokio::time::sleep(IDLE).await;
    assert_eq!(
        listed(&mut run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 1,
            ..fresh
        })
    );
    tokio::time::sleep(IDLE * 3).await;
    assert_eq!(refreshes(&run, "/a"), 2);
    run.send(ClientCommand::Child {
        agent: path("/a"),
        command: Box::new(ClientCommand::Cancel),
    })
    .await;
    assert_eq!(
        listed(&mut run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 2,
            limit: 2,
            paused: true,
        })
    );
    let run = run.quit().await;
    assert_eq!(
        warm_changes(&run, "/a"),
        [(1, 2, false), (2, 2, false), (2, 2, true)]
    );
    assert!(warm_changes(&run, "/b").is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_ended_child_is_refreshed_and_announced_no_more() {
    let mut run = start(
        "warm-end",
        marked(),
        vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    run.send(ClientCommand::EndAgent { agent: path("/a") })
        .await;
    tokio::time::sleep(IDLE * 4).await;
    let run = run.quit().await;
    assert_eq!(refreshes(&run, "/a"), 0);
    assert!(refresh_records(&run, "/a").is_empty());
    assert!(warm_changes(&run, "/a").is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_main_session_is_announced_paused_at_the_start_then_armed() {
    let setup = Setup {
        keep_warm_main: true,
        ..limit(2)
    };
    let mut run = start(
        "warm-main-announced",
        setup,
        vec![("/", vec![done("hi"), done("warm")])],
    )
    .await;
    run.until(
        "main's keep-warm",
        |e| matches!(e, AgentEvent::KeepWarmChanged { agent, .. } if agent.is_root()),
    )
    .await;
    run.say("hello").await;
    assert!(matches!(
        run.root_ended().await,
        TurnOutcome::Completed { .. }
    ));
    tokio::time::sleep(IDLE).await;
    let run = run.quit().await;
    assert_eq!(
        warm_changes(&run, "/"),
        [(0, 2, true), (0, 2, false), (1, 2, false)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_switch_made_mid_turn_leaves_the_row_paused_when_the_turn_arms() {
    let gate = Arc::new(Semaphore::new(0));
    let setup = Setup {
        endpoints: vec![endpoint(ENV), endpoint("b")],
        keep_warm_main: true,
        ..limit(2)
    };
    let mut run = start(
        "warm-switch-mid-turn",
        setup,
        vec![("/", vec![gated(done("hi"), &gate)])],
    )
    .await;
    run.say("hello").await;
    run.until("the turn's request", |e| {
        matches!(e, AgentEvent::StepStarted { .. })
    })
    .await;
    let request = run.request();
    run.send(ClientCommand::shortcut(
        request,
        Some("b".into()),
        None,
        None,
    ))
    .await;
    run.until(
        "the switch",
        |e| matches!(e, AgentEvent::SettingsChanged { answers: Some(r), .. } if *r == request),
    )
    .await;
    gate.add_permits(1);
    run.root_ended().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let run = run.quit().await;
    assert_eq!(warm_changes(&run, "/").last(), Some(&(0, 2, true)));
}

#[tokio::test(start_paused = true)]
async fn the_main_session_is_not_announced_when_keep_warm_is_off_or_the_limit_is_0() {
    for setup in [
        marked(),
        Setup {
            keep_warm_main: true,
            ..limit(0)
        },
    ] {
        let mut run = start("warm-main-off", setup, vec![("/", vec![done("hi")])]).await;
        run.say("hello").await;
        run.root_ended().await;
        let run = run.quit().await;
        assert!(warm_changes(&run, "/").is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_resumed_kept_warm_child_lists_as_paused_until_its_next_turn() {
    let mut run = start(
        "warm-resume-paused",
        marked(),
        vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    let old = run.quit().await;
    let mut back = super::resume::resume(
        old,
        marked(),
        vec![
            ("/a", vec![done("again"), done("warm")]),
            ("/", vec![done("noted")]),
        ],
    )
    .await;
    assert_eq!(
        listed(&mut back.run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 0,
            limit: 8,
            paused: true,
        })
    );
    back.run
        .send(ClientCommand::Child {
            agent: path("/a"),
            command: Box::new(ClientCommand::send("c1", "once more")),
        })
        .await;
    back.run.child_ended("/a").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        listed(&mut back.run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 0,
            limit: 8,
            paused: false,
        })
    );
    back.run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn a_restarted_idle_child_is_armed_with_its_count_but_a_stopped_one_is_paused() {
    let mut run = start(
        "warm-restarted",
        ticking(8),
        vec![
            ("/a", reports()),
            ("/s", reports()),
            ("/", vec![done("noted"); 4]),
        ],
    )
    .await;
    run.spawn(kept_warm("a", "Work.")).await;
    run.spawn(kept_warm("s", "Work.")).await;
    idle_children(&mut run, &["/a", "/s"]).await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    let child = run.providers.get("/s");
    child.clear();
    child.push([hanging("unfinished")]);
    let before = run.requests("/s").len();
    run.send(super::resume::child_send("/s", "stop", "Work again."))
        .await;
    assert!(until(|| run.requests("/s").len() == before + 1).await);
    run.send(super::resume::cancel("/s")).await;
    assert!(matches!(
        run.child_ended("/s").await,
        TurnOutcome::Cancelled { .. }
    ));
    let run = run.quit().await;
    let mut back = super::resume::resume(
        run,
        Setup {
            restarted: true,
            ..ticking(8)
        },
        vec![],
    )
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        listed(&mut back.run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 1,
            limit: 8,
            paused: false
        })
    );
    assert_eq!(
        listed(&mut back.run, "/s").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 0,
            limit: 8,
            paused: true
        })
    );
    back.run.quit().await;
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_missed_is_announced_as_a_pause() {
    let mut run = start(
        "warm-missed",
        marked(),
        vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    tokio::time::sleep(IDLE * 3).await;
    assert_eq!(
        listed(&mut run, "/a").await,
        Some(wisp_protocol::KeepWarm {
            refreshes: 1,
            limit: 8,
            paused: true,
        })
    );
    let run = run.quit().await;
    assert_eq!(
        refresh_records(&run, "/a"),
        [wisp_protocol::RefreshOutcome::Missed]
    );
    assert_eq!(warm_changes(&run, "/a"), [(1, 8, true)]);
}

#[tokio::test(start_paused = true)]
async fn an_idle_compaction_of_main_announces_a_pause() {
    let setup = Setup {
        keep_warm_main: true,
        ..limit(2)
    };
    let mut run = start(
        "warm-compact",
        setup,
        vec![
            ("/", vec![done("hi"), done("summary"), done("after")]),
            (
                "/a",
                vec![
                    uses(&[report_call("r1", "Done")]),
                    done("summary"),
                    done("again"),
                    done("warm"),
                ],
            ),
        ],
    )
    .await;
    run.say("hello").await;
    run.root_ended().await;
    let request = run.request();
    run.send(ClientCommand::Compact {
        focus: None,
        request,
    })
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    let request = run.request();
    run.send(child(
        "/a",
        ClientCommand::Compact {
            focus: None,
            request,
        },
    ))
    .await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 0);
    run.send(child("/a", ClientCommand::send("c1", "once more")))
        .await;
    idle_children(&mut run, &["/a"]).await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    let run = run.quit().await;
    assert_eq!(
        warm_changes(&run, "/"),
        [(0, 2, true), (0, 2, false), (0, 2, true)]
    );
    assert_eq!(warm_changes(&run, "/a"), [(0, 2, true), (0, 2, false)]);
    main_spend_follows_each_cost(&run);
}

#[tokio::test(start_paused = true)]
async fn a_completed_turn_that_leaves_no_anchor_announces_a_pause() {
    let setup = Setup {
        digests: false,
        ..limit(2)
    };
    let mut run = start(
        "warm-no-anchor",
        setup,
        vec![("/a", reports()), ("/", vec![done("noted"), done("noted")])],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    tokio::time::sleep(IDLE).await;
    let run = run.quit().await;
    assert_eq!(refreshes(&run, "/a"), 0);
    assert_eq!(warm_changes(&run, "/a"), [(0, 2, true)]);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_landing_after_a_turn_started_announces_nothing() {
    let gate = Arc::new(Semaphore::new(0));
    let mut run = start(
        "warm-detached",
        limit(2),
        vec![
            (
                "/a",
                vec![
                    uses(&[report_call("r1", "Done")]),
                    gated(done("warm"), &gate),
                    uses(&[report_call("r2", "Again")]),
                ],
            ),
            ("/", vec![done("noted"), done("noted"), done("noted")]),
        ],
    )
    .await;
    run.spawn(kept_warm("a", "Look.")).await;
    idle_children(&mut run, &["/a"]).await;
    tokio::time::sleep(IDLE).await;
    assert_eq!(refreshes(&run, "/a"), 1);
    run.send(ClientCommand::Child {
        agent: path("/a"),
        command: Box::new(ClientCommand::send("c1", "once more")),
    })
    .await;
    run.child_ended("/a").await;
    gate.add_permits(1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let run = run.quit().await;
    assert_eq!(
        refresh_records(&run, "/a"),
        [wisp_protocol::RefreshOutcome::Read]
    );
    assert!(warm_changes(&run, "/a").is_empty());
}
