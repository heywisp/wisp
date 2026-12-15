use super::*;
use crate::events::{Changed, settings_changed};
use crate::shared::{change, named};
use wisp_protocol::ClientCommand;
use wisp_protocol::plan_usage::{
    Percent, PlanUsage, UsageAction, UsageScope, UsageSource, UsageState, UsageWindow,
};

#[tokio::test(start_paused = true)]
async fn plan_usage_is_local_correlated_and_keeps_stop_controls_at_every_width() {
    let mode = Mode::Dark;
    for glyphs in [GlyphSet::Ascii, GlyphSet::Unicode] {
        for width in [40, 80, 120] {
            let mut facts = facts();
            facts.endpoint_name = Some("chatgpt".into());
            facts.credential = Some(Credential::ChatGptPlan);
            facts.endpoints = vec![wisp_tui::app::endpoint_card::endpoint_facts_of(&catalogue(
                "chatgpt",
            ))];
            let mut options = options(Start::Stalled);
            options.theme = Theme::new(mode, Depth::TrueColor);
            options.glyphs = glyphs;
            steering::steering_facts(Screen::new(30, width), options, facts, |mut a| async move {
                assert!(matches!(
                    a.next().await,
                    ClientCommand::PlanUsage {
                        action: UsageAction::Subscribe,
                        ..
                    }
                ));
                let now = fixed_now().as_second();
                let window = UsageWindow {
                    key: "weekly".into(),
                    label: "Weekly".into(),
                    duration_seconds: Some(604800),
                    scope: UsageScope::All,
                    used_percent: Some(Percent::try_from(96.0).unwrap()),
                    resets_at: Some(now + 3600),
                    observed_at: now,
                    source: UsageSource::ResponseHeader,
                };
                let state = UsageState {
                    snapshot: Some(PlanUsage::new(None, vec![window.clone()]).unwrap()),
                    loading: false,
                    stale: false,
                    error: None,
                };
                a.emit(AgentEvent::PlanUsageChanged {
                    request: None,
                    endpoint: "chatgpt".into(),
                    state: state.clone(),
                })
                .await;
                let before = a.settle().await.join("\n");
                a.emit(AgentEvent::turn_started(1)).await;
                a.emit(AgentEvent::StepStarted { step: 1 }).await;
                let lines = a.settle().await.join("\n");

                assert!(lines.contains("esc"), "{width}: {lines}");
                a.emit(completed()).await;
                let after = a.settle().await.join("\n");
                sleep(Duration::from_secs(10)).await;
                let settled = a.settle().await.join("\n");
                insta::assert_snapshot!(
                    format!("usage-page-{width}-{mode:?}-{glyphs:?}"),
                    format!(
                        "BEFORE\n{before}\nRUNNING\n{lines}\nAFTER\n{after}\nSETTLED\n{settled}"
                    )
                );
                a.nothing_sent().await;
            })
            .await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn idle_usage_expires_without_events_or_input_in_every_motion_mode() {
    use std::sync::atomic::AtomicI64;
    use wisp_render::motion::MotionPolicy;
    static NOW: AtomicI64 = AtomicI64::new(0);
    fn clock() -> jiff::Timestamp {
        jiff::Timestamp::from_second(NOW.load(Ordering::SeqCst)).unwrap()
    }
    for motion in [MotionPolicy::Full, MotionPolicy::Reduced] {
        for reset in [false, true] {
            let start = fixed_now().as_second();
            NOW.store(start, Ordering::SeqCst);
            let mut facts = facts();
            facts.endpoint_name = Some("chatgpt".into());
            facts.model = "m".into();
            facts.credential = Some(Credential::ChatGptPlan);
            let mut options = options(Start::Stalled);
            options.now = clock;
            options.motion = motion;
            steering::steering_facts(Screen::new(30, 160), options, facts, |mut a| async move {
                a.next().await;
                let window = UsageWindow {
                    key: "weekly".into(),
                    label: "Weekly".into(),
                    duration_seconds: Some(604800),
                    scope: UsageScope::All,
                    used_percent: Some(Percent::try_from(50.0).unwrap()),
                    resets_at: reset.then_some(start + 2),
                    observed_at: if reset { start } else { start - 898 },
                    source: UsageSource::ResponseHeader,
                };
                a.emit(AgentEvent::PlanUsageChanged {
                    request: None,
                    endpoint: "chatgpt".into(),
                    state: UsageState {
                        snapshot: Some(PlanUsage::new(None, vec![window]).unwrap()),
                        loading: false,
                        stale: false,
                        error: None,
                    },
                })
                .await;
                let before = a.settle().await.join("\n");
                assert!(
                    before.contains("50% used") && !before.contains("stale"),
                    "{before}"
                );
                NOW.store(start + 3, Ordering::SeqCst);
                sleep(Duration::from_secs(3)).await;
                let after = a.screen.steady().join("\n");
                assert!(after.contains("stale"), "{motion:?} reset={reset}: {after}");
                a.nothing_sent().await;
            })
            .await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn enabling_claude_usage_clears_an_inactive_off_result_without_background_lookup() {
    use wisp_protocol::settings::{Layer, SettingValue, When};
    let mut facts = facts();
    facts.claude_usage = false;
    facts.endpoints = vec![wisp_render::chrome::EndpointFacts {
        models: Vec::new(),
        mark: crate::mockup_mark("claude"),
        name: "claude".into(),
        provider: "anthropic".into(),
        credential: Some(Credential::AnthropicPlan),
        reach: Some(Endpoint::Official),
        host: None,
        unavailable: None,
        priced: true,
        expired: false,
        key_var: None,
        complete: false,
        default_model: None,
    }];
    steering::steering_facts(Screen::new(30, 80), options(Start::Stalled), facts, |mut a| async move {
        a.emit(AgentEvent::PlanUsageChanged { request: None, endpoint: "claude".into(), state: UsageState { snapshot: None, loading: false, stale: false, error: Some(wisp_protocol::plan_usage::PlanUsageError::Disabled) } }).await;
        let change = change(named("claude_usage"), Some(SettingValue::Bool(true)), Layer::Session, When::Now);
        a.emit(settings_changed(Changed { endpoint: "claude-api".into(), model: "test-model".into(), changes: vec![change], ..Changed::default() })).await;
        a.nothing_sent().await;
        a.emit(settings_changed(Changed { endpoint: "claude".into(), model: "test-model".into(), ..Changed::default() })).await;
        a.emit(AgentEvent::turn_started(1)).await;
        assert!(matches!(a.next().await, ClientCommand::PlanUsage { endpoint, action: UsageAction::Subscribe, .. } if endpoint == "claude"));
    }).await;
}

fn measured(percent: f64) -> UsageState {
    let now = fixed_now().as_second();
    let mut snapshot = PlanUsage::new(
        None,
        vec![UsageWindow {
            key: "weekly".into(),
            label: "Weekly".into(),
            duration_seconds: Some(604800),
            scope: UsageScope::All,
            used_percent: Some(Percent::try_from(percent).unwrap()),
            resets_at: Some(now + 3600),
            observed_at: now,
            source: UsageSource::UsageEndpoint,
        }],
    )
    .unwrap();
    snapshot.plan_tier = Some(wisp_protocol::plan_usage::PlanTier::Pro);
    UsageState {
        snapshot: Some(snapshot),
        loading: false,
        stale: false,
        error: None,
    }
}

fn catalogue(name: &str) -> wisp_protocol::settings::EndpointSummary {
    wisp_protocol::settings::EndpointSummary {
        models: Vec::new(),
        mark: crate::mockup_mark(name),
        name: name.into(),
        provider: "openai".into(),
        credential: Some(wisp_protocol::settings::CredentialKind::Other(
            "chatgpt_subscription".into(),
        )),
        official: Some(true),
        host: None,
        unavailable: None,
        priced: true,
        default: false,
        keys_file: false,
        expired: false,
        key_var: None,
        voice_model: None,
        complete: false,
        default_model: None,
    }
}

#[tokio::test(start_paused = true)]
async fn auth_logout_evicts_cached_windows_and_tier_before_catalogue_removal() {
    auth_outcome_evicts_usage(false).await;
}

#[tokio::test(start_paused = true)]
async fn auth_re_sign_in_evicts_cached_usage() {
    auth_outcome_evicts_usage(true).await;
}

async fn auth_outcome_evicts_usage(reauthorize: bool) {
    use wisp_protocol::subscription_auth::{
        AuthCommand, AuthEvent, AuthOutcome, ChallengeKind, LocalState, PrivateChallenge,
        SubscriptionEndpoint, SubscriptionProvider,
    };
    let mut f = facts();
    f.endpoint_name = Some("work".into());
    f.credential = Some(Credential::ChatGptPlan);
    f.endpoints = ["work"]
        .into_iter()
        .map(|name| wisp_render::chrome::EndpointFacts {
            models: Vec::new(),
            mark: crate::mockup_mark(name),
            name: name.into(),
            provider: "openai".into(),
            credential: Some(Credential::ChatGptPlan),
            reach: Some(Endpoint::Official),
            host: None,
            unavailable: None,
            priced: true,
            expired: false,
            key_var: None,
            complete: false,
            default_model: None,
        })
        .collect();
    steering::steering_facts(
        Screen::new(30, 120),
        options(Start::Stalled),
        f,
        |mut a| async move {
            let ClientCommand::PlanUsage {
                request,
                action: UsageAction::Subscribe,
                ..
            } = a.next().await
            else {
                panic!("refresh")
            };
            a.emit(AgentEvent::PlanUsageChanged {
                request: Some(request),
                endpoint: "work".into(),
                state: measured(67.0),
            })
            .await;
            let before = a.settle().await.join("
");
            assert!(before.contains("67%"), "{before}");
            if reauthorize {
                a.paste("/login work").key(KeyCode::Enter);
                let ClientCommand::SubscriptionAuth {
                    command:
                        AuthCommand::Start {
                            request: login,
                            reauthorize,
                            ..
                        },
                } = a.next().await
                else {
                    panic!("login start")
                };
                assert!(reauthorize);
                a.emit(AgentEvent::SubscriptionAuth {
                    event: AuthEvent {
                        request: login,
                        outcome: AuthOutcome::Challenge {
                            challenge: PrivateChallenge {
                                login,
                                provider: SubscriptionProvider::ChatGpt,
                                alias: "work".into(),
                                kind: ChallengeKind::BrowserLoopback,
                                authorization_url: wisp_protocol::Secret::new(
                                    "https://example.invalid/authorize",
                                ),
                                expires_in_secs: 600,
                                opened: false,
                            },
                        },
                    },
                })
                .await;
                let ClientCommand::SubscriptionAuth {
                    command: AuthCommand::Finish { request, .. },
                } = a.next().await
                else {
                    panic!("login finish")
                };
                a.emit(AgentEvent::SubscriptionAuth {
                    event: AuthEvent {
                        request,
                        outcome: AuthOutcome::Ready {
                            endpoint: SubscriptionEndpoint {
                                alias: "work".into(),
                                provider: SubscriptionProvider::ChatGpt,
                                storage: None,
                                is_default: false,
                                state: LocalState::Working,
                            },
                            previous_cleanup_pending: false,
                        },
                    },
                })
                .await;
                a.key(KeyCode::Enter);
            } else {
                a.paste("/logout work").key(KeyCode::Enter);
                let ClientCommand::SubscriptionAuth {
                    command: AuthCommand::Logout { request, .. },
                } = a.next().await
                else {
                    panic!("logout")
                };
                a.emit(AgentEvent::SubscriptionAuth {
                    event: AuthEvent {
                        request,
                        outcome: serde_json::from_str(
                            r#"{"outcome":"logged_out","alias":"work","remote_revoked":false,"cleanup_pending":false}"#,
                        )
                        .unwrap(),
                    },
                })
                .await;
            }
            let after = a.settle().await.join("
");
            assert!(!after.contains("67%"), "{after}");
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn expired_usage_status_uses_the_shared_sign_in_hint() {
    for expired in [false, true] {
        let mut f = facts();
        f.endpoint_name = Some("chatgpt".into());
        f.credential = Some(Credential::ChatGptPlan);
        f.endpoints = vec![wisp_render::chrome::EndpointFacts {
            models: Vec::new(),
            mark: crate::mockup_mark("chatgpt"),
            name: "chatgpt".into(),
            provider: "openai".into(),
            credential: Some(Credential::ChatGptPlan),
            reach: Some(Endpoint::Official),
            host: None,
            unavailable: None,
            priced: true,
            expired,
            key_var: None,
            complete: false,
            default_model: None,
        }];
        steering::steering_facts(
            Screen::new(30, 120),
            options(Start::Stalled),
            f,
            |mut a| async move {
                if !expired {
                    let ClientCommand::PlanUsage {
                        request,
                        action: UsageAction::Subscribe,
                        ..
                    } = a.next().await
                    else {
                        panic!("subscribe")
                    };
                    a.emit(AgentEvent::PlanUsageChanged {
                        request: Some(request),
                        endpoint: "chatgpt".into(),
                        state: UsageState {
                            snapshot: None,
                            loading: false,
                            stale: false,
                            error: Some(
                                wisp_protocol::plan_usage::PlanUsageError::AuthenticationRequired,
                            ),
                        },
                    })
                    .await;
                    let status = a.settle().await.join("\n");
                    assert!(
                        status.contains("sign-in expired · /login --name chatgpt"),
                        "{status}"
                    );
                }
            },
        )
        .await;
    }
}

async fn sign_work_in_again(
    a: &mut steering::Agent,
    login: wisp_protocol::RequestId,
    endpoints: Vec<wisp_protocol::settings::EndpointSummary>,
) {
    use wisp_protocol::subscription_auth::{
        AuthCommand, AuthEvent, AuthOutcome, ChallengeKind, LocalState, PrivateChallenge,
        SubscriptionEndpoint, SubscriptionProvider,
    };
    a.emit(AgentEvent::SubscriptionAuth {
        event: AuthEvent {
            request: login,
            outcome: AuthOutcome::Challenge {
                challenge: PrivateChallenge {
                    login,
                    provider: SubscriptionProvider::ChatGpt,
                    alias: "work".into(),
                    kind: ChallengeKind::BrowserLoopback,
                    authorization_url: wisp_protocol::Secret::new(
                        "https://example.invalid/authorize",
                    ),
                    expires_in_secs: 600,
                    opened: false,
                },
            },
        },
    })
    .await;
    let ClientCommand::SubscriptionAuth {
        command: AuthCommand::Finish { request, .. },
    } = a.next().await
    else {
        panic!("login finish")
    };
    a.emit(AgentEvent::EndpointsChanged {
        endpoints,
        on_accounts: None,
    })
    .await;
    a.emit(AgentEvent::SubscriptionAuth {
        event: AuthEvent {
            request,
            outcome: AuthOutcome::Ready {
                endpoint: SubscriptionEndpoint {
                    alias: "work".into(),
                    provider: SubscriptionProvider::ChatGpt,
                    storage: None,
                    is_default: false,
                    state: LocalState::Working,
                },
                previous_cleanup_pending: false,
            },
        },
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn active_re_sign_in_restores_interest_after_catalogue_then_ready() {
    use wisp_protocol::subscription_auth::AuthCommand;
    let mut f = facts();
    f.provider = "openai".into();
    f.endpoint_name = Some("work".into());
    f.credential = Some(Credential::ChatGptPlan);
    f.endpoints = vec![wisp_render::chrome::EndpointFacts {
        models: Vec::new(),
        mark: crate::mockup_mark("work"),
        name: "work".into(),
        provider: "openai".into(),
        credential: Some(Credential::ChatGptPlan),
        reach: Some(Endpoint::Official),
        host: None,
        unavailable: None,
        priced: true,
        expired: false,
        key_var: None,
        complete: false,
        default_model: None,
    }];
    steering::steering_facts(
        Screen::new(30, 120),
        options(Start::Stalled),
        f,
        |mut a| async move {
            let ClientCommand::PlanUsage {
                request,
                action: UsageAction::Subscribe,
                ..
            } = a.next().await
            else {
                panic!("initial subscribe")
            };
            a.emit(AgentEvent::PlanUsageChanged {
                request: Some(request),
                endpoint: "work".into(),
                state: measured(67.0),
            })
            .await;
            assert!(a.settle().await.join("\n").contains("67% used"));
            a.paste("/login work").key(KeyCode::Enter);
            let ClientCommand::SubscriptionAuth {
                command:
                    AuthCommand::Start {
                        request: login,
                        reauthorize,
                        ..
                    },
            } = a.next().await
            else {
                panic!("login start")
            };
            assert!(reauthorize);
            sign_work_in_again(&mut a, login, vec![catalogue("work")]).await;
            let ClientCommand::PlanUsage {
                request: renewed,
                endpoint,
                action: UsageAction::Subscribe,
            } = a.next().await
            else {
                panic!("renewed subscribe")
            };
            assert_eq!(endpoint, "work");
            a.key(KeyCode::Enter);
            assert!(!a.settle().await.join("\n").contains("67% used"));
            let mut fresh = measured(24.0);
            fresh.snapshot.as_mut().unwrap().plan_tier =
                Some(wisp_protocol::plan_usage::PlanTier::Plus);
            a.emit(AgentEvent::PlanUsageChanged {
                request: Some(renewed),
                endpoint: "work".into(),
                state: fresh,
            })
            .await;
            let status = a.settle().await.join("\n");
            assert!(status.contains("24% used"), "{status}");
            assert!(!status.contains("67% used"), "{status}");
            a.nothing_sent().await;
        },
    )
    .await;
}
