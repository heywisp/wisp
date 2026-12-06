use super::*;
use crate::testing::trimmed;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use wisp_protocol::plan_usage::{PlanUsage, UsageScope, UsageSource, UsageWindow};
use wisp_render::chrome::context::MeterLevel::{Calm, Over, Warning};
use wisp_render::styled::Look;
use wisp_render::theme::Token;
use wisp_render::theme::glyphs::GlyphSet;

const NOW: i64 = 1_893_508_000;

fn account(name: &str, kind: AccountKind, held: Held, health: Health) -> Account {
    Account {
        mark: wisp_render::chrome::account::mockup_mark(name),
        name: name.to_owned(),
        kind,
        held,
        health,
        host: None,
        off: None,
    }
}

fn chatgpt(name: &str) -> Account {
    account(
        name,
        AccountKind::ChatGpt,
        Held::Subscription(SubscriptionProvider::ChatGpt),
        Health::SignedIn,
    )
}

fn usage(five: Option<f64>, week: Option<f64>) -> Option<UsageState> {
    let window = |key: &str, duration: u64, used: f64| UsageWindow {
        key: key.to_owned(),
        label: key.to_owned(),
        duration_seconds: Some(duration),
        scope: UsageScope::All,
        used_percent: Some(used.try_into().unwrap()),
        resets_at: None,
        observed_at: 0,
        source: UsageSource::UsageEndpoint,
    };
    let windows = [("five", 18_000, five), ("week", 604_800, week)]
        .into_iter()
        .filter_map(|(key, duration, used)| Some(window(key, duration, used?)))
        .collect();
    Some(UsageState {
        snapshot: Some(PlanUsage::new(None, windows).unwrap()),
        loading: false,
        stale: false,
        error: None,
    })
}

fn failed(error: PlanUsageError) -> Option<UsageState> {
    Some(UsageState {
        snapshot: None,
        loading: false,
        stale: true,
        error: Some(error),
    })
}

fn looked(pairs: &[(&str, Option<UsageState>)]) -> Looked {
    pairs
        .iter()
        .map(|(name, state)| ((*name).to_owned(), state.clone()))
        .collect()
}

fn listed(list: Vec<Account>, default: Option<&str>) -> Accounts {
    Accounts {
        list,
        default: default.map(str::to_owned),
        ..Accounts::default()
    }
}

fn mockups() -> Vec<(Accounts, Looked)> {
    let mut gateway = account(
        "team-gateway",
        AccountKind::Gateway,
        Held::Stored,
        Health::SignedIn,
    );
    gateway.host = Some("gateway.example.com".to_owned());
    let mut missing = account(
        "work-api",
        AccountKind::ClaudeApi,
        Held::Stored,
        Health::KeyMissing,
    );
    missing.host = Some("api.anthropic.com".to_owned());
    let openai = account(
        "openai-api",
        AccountKind::OpenAiApi,
        Held::Stored,
        Health::SignedIn,
    );
    vec![
        (
            listed(
                vec![
                    claude("claude1", Health::SignedIn),
                    claude("claude2", Health::SignedIn),
                    missing,
                    gateway,
                ],
                Some("claude1"),
            ),
            looked(&[
                ("claude1", usage(Some(42.0), Some(18.0))),
                ("claude2", usage(Some(87.0), Some(64.0))),
            ]),
        ),
        (
            listed(
                vec![
                    chatgpt("chatgpt"),
                    claude("claude1", Health::SignedIn),
                    claude("claude2", Health::Expired),
                    openai,
                ],
                Some("openai-api"),
            ),
            looked(&[
                ("chatgpt", usage(Some(12.0), Some(31.0))),
                ("claude1", usage(Some(42.0), Some(18.0))),
                ("claude2", failed(PlanUsageError::AuthenticationRequired)),
            ]),
        ),
        (
            listed(
                vec![
                    chatgpt("chatgpt"),
                    claude("claude1", Health::SignedIn),
                    claude("claude2", Health::SignedIn),
                ],
                Some("claude1"),
            ),
            looked(&[
                ("chatgpt", usage(None, Some(31.0))),
                ("claude1", None),
                ("claude2", usage(Some(100.0), Some(64.0))),
            ]),
        ),
        (
            listed(
                vec![
                    claude("claude-personal", Health::SignedIn),
                    claude("claude1", Health::SignedIn),
                ],
                Some("claude1"),
            ),
            looked(&[
                ("claude-personal", usage(Some(87.5), Some(64.0))),
                ("claude1", usage(Some(42.0), Some(18.0))),
            ]),
        ),
    ]
}

#[test]
fn account_json_keeps_the_panels_order_and_usage_without_hosts() {
    let (mut accounts, mut looked) = mockups().pop().unwrap();
    let key = "CANARYshorty".to_ascii_lowercase();
    let mut api = account(
        &format!("work-{key}"),
        AccountKind::Gateway,
        Held::Stored,
        Health::KeyMissing,
    );
    api.host = Some("gateway.example.com".to_owned());
    accounts.list.insert(0, api);
    looked.insert(
        "claude1".to_owned(),
        failed(PlanUsageError::Throttled {
            retry_at: Some(NOW),
        }),
    );
    let cache = PlanUsageCache::default();
    let held = wisp_core::session::Redactions::new([key.clone()]);
    let line = json::status_line(
        &rows(&accounts, None, &looked, NOW, None),
        &looked,
        &cache,
        None,
        &held,
    )
    .unwrap();
    assert!(
        !line.contains(&key),
        "the alias and its fix must mask the saved key"
    );
    assert_eq!(
        line,
        concat!(
            r#"{"accounts":[{"name":"claude-personal","kind":"claude_subscription","billing":"subscription","starts_new_chats":false,"needs":null,"fix":null,"usage":{"read_at":0,"stale":false,"error":null,"retry_at":null,"windows":["#,
            r#"{"key":"five","label":"five","used_percent":87.5,"resets_at":null},{"key":"week","label":"week","used_percent":64.0,"resets_at":null}]}},"#,
            r#"{"name":"claude1","kind":"claude_subscription","billing":"subscription","starts_new_chats":true,"needs":null,"fix":null,"usage":{"read_at":null,"stale":true,"error":"throttled","retry_at":1893508000,"windows":[]}},"#,
            r#"{"name":"work-[redacted]","kind":"gateway","billing":"api","starts_new_chats":false,"needs":"key missing","fix":"wisp login work-[redacted]","usage":null}]}"#,
        )
    );
}

#[test]
fn final_account_snapshot_holds_new_aliases_and_masks_cells_before_layout() {
    let scratch = tempfile::tempdir().unwrap();
    let keychain = crate::keychain::Keychain::off();
    let config = scratch.path().join("config.toml");
    let ctx = Context {
        config: None,
        ..crate::card::test_context(scratch.path(), &config, &keychain)
    };
    fn host_canary() -> String {
        format!("canary{}", "h".repeat(54))
    }
    const KEY: &str = "canaryshorty";
    let host_key = host_canary();
    let mut initial = crate::resume::tests::sources_with(
        "[endpoints.old]\nauth = 'api_key'\nkey_env = 'TEST_KEY'\n",
    );
    initial.inputs = initial
        .inputs
        .with_env(&|name| (name == "TEST_KEY").then(host_canary));
    let before = super::super::output_redactions(&initial);
    assert_eq!(before.scrub(KEY), KEY);
    assert_eq!(before.scrub(&host_key), "[redacted]");
    let mut final_sources = crate::resume::tests::sources_with(&format!(
        "[endpoints.{KEY}]\nauth = 'api_key'\nkey_env = 'TEST_KEY'\nurl = 'http://{host_key}.test/wisp'\n"
    ));
    final_sources.inputs = final_sources
        .inputs
        .with_env(&|name| (name == "TEST_KEY").then(|| KEY.to_owned()));
    let (accounts, output) = gather_output(&ctx, final_sources, None, Some(&before)).unwrap();
    let path = "~/.config/wisp/credentials.json";
    assert_eq!(output.line(path), path);
    let cache = PlanUsageCache::default();
    let looked = Looked::new();
    let json = json::status_line(
        &rows(&accounts, None, &looked, NOW, None),
        &looked,
        &cache,
        output.home,
        &output.held,
    )
    .unwrap();
    assert!(json.contains(r#""name":"[redacted]""#) && !json.contains(KEY));
    let glyphs = Glyphs::of(GlyphSet::Unicode);
    let mut expected = accounts.clone();
    expected.list[0].name = "[redacted]".to_owned();
    expected.list[0].host = Some("[redacted].test".to_owned());
    for (columns, intact) in [(40, false), (120, true)] {
        let mut accounts = accounts.clone();
        let short_host = format!("{KEY}.test");
        if intact {
            accounts.list[0].host = Some(short_host.clone());
        }
        let render = |accounts, output| {
            panel(
                accounts,
                None,
                &looked,
                (columns, &glyphs, false),
                NOW,
                output,
            )
        };
        let raw = text(&render(&accounts, None));
        let shown = render(&accounts, Some(&output));
        assert_eq!(shown, render(&expected, None));
        if intact {
            assert!(raw.contains(&short_host));
        } else {
            assert!(raw.contains(&host_key[..12]) && !raw.contains(&host_key));
        }
    }
}

fn text(lines: &[StyledLine]) -> String {
    trimmed(lines)
        .iter()
        .map(|row| format!("{row}\n"))
        .collect()
}

fn shown(accounts: &Accounts, only: Option<&str>, found: &Looked, room: usize) -> String {
    text(&panel(
        accounts,
        only,
        found,
        (room, &Glyphs::of(GlyphSet::Unicode), true),
        NOW,
        None,
    ))
}

fn claude(name: &str, health: Health) -> Account {
    account(
        name,
        AccountKind::ClaudeSubscription,
        Held::Subscription(SubscriptionProvider::Claude),
        health,
    )
}

fn example() -> Accounts {
    Accounts {
        list: vec![
            claude("claude-subscription", Health::SignedIn),
            claude("claude-work", Health::Expired),
            chatgpt("chatgpt"),
            account(
                "claude-api",
                AccountKind::ClaudeApi,
                Held::Variable {
                    var: "ANTHROPIC_API_KEY".to_owned(),
                    keys_file: true,
                },
                Health::SignedIn,
            ),
            account(
                "claude-api-2",
                AccountKind::ClaudeApi,
                Held::Stored,
                Health::KeyMissing,
            ),
            account(
                "claude-token",
                AccountKind::ClaudeSubscription,
                Held::SetupToken,
                Health::SignedIn,
            ),
        ],
        default: Some("claude-subscription".to_owned()),
        keys_file: "~/.config/wisp/.env".to_owned(),
        shadowed: None,
        ..Accounts::default()
    }
}

#[test]
fn status_lists_every_account_where_new_chats_start_and_each_next_step() {
    for (set, set_name) in [(GlyphSet::Unicode, "Unicode"), (GlyphSet::Ascii, "Ascii")] {
        let glyphs = Glyphs::of(set);
        for width in [40, 76, 77, 80, 120] {
            let mut all = String::new();
            for (accounts, found) in mockups() {
                all.push_str(&text(&panel(
                    &accounts,
                    None,
                    &found,
                    (width, &glyphs, true),
                    NOW,
                    None,
                )));
            }
            let (accounts, found) = &mockups()[1];
            all.push_str(&text(&panel(
                accounts,
                Some("claude2"),
                found,
                (width, &glyphs, true),
                NOW,
                None,
            )));
            all.push_str(&text(&panel(
                &Accounts::default(),
                None,
                &Looked::new(),
                (width, &glyphs, true),
                NOW,
                None,
            )));
            for line in all.lines() {
                assert!(line.chars().count() <= width, "{line}");
                assert!(set == GlyphSet::Unicode || line.is_ascii(), "{line}");
            }
            assert_eq!(
                wisp_render::chrome::account::vocabulary_slips(&all),
                Vec::<&str>::new()
            );
            insta::assert_snapshot!(format!("status_{width}_Dark_{set_name}"), all);
        }
    }
    let (accounts, _) = &mockups()[0];
    for width in [40, 80] {
        let read = shown(accounts, None, &mockups()[0].1, width);
        for found in [
            looked(&[("claude1", None), ("claude2", None)]),
            looked(&[
                ("claude1", failed(PlanUsageError::Network)),
                (
                    "claude2",
                    failed(PlanUsageError::Throttled { retry_at: None }),
                ),
            ]),
        ] {
            let other = shown(accounts, None, &found, width);
            assert!(other.contains(wisp_render::chrome::accounts::USAGE_UNAVAILABLE));
            assert_eq!(read.lines().count(), other.lines().count(), "{other}");
            for (a, b) in read.lines().zip(other.lines()) {
                assert_eq!(a.chars().count(), b.chars().count(), "{b}");
                let x = |line: &str| line.find("starts").map(|at| line[..at].chars().count());
                assert_eq!(x(a), x(b), "{b}");
            }
        }
    }
    let rounded = listed(vec![claude("claude1", Health::SignedIn)], None);
    for (value, shown, level, model_only) in [
        (37.5, "37%", Calm, false),
        (99.6, "99%", Over, false),
        (99.4, "99%", Over, false),
        (0.4, "0%", Calm, false),
        (100.0, "100%", Over, false),
        (74.6, "74%", Calm, false),
        (89.6, "89%", Warning, false),
        (99.6, "99%", Over, true),
    ] {
        let mut state = usage(Some(value), Some(89.6)).unwrap();
        if model_only {
            let windows = &mut state.snapshot.as_mut().unwrap().windows;
            windows.truncate(1);
            windows[0].duration_seconds = None;
            windows[0].scope = UsageScope::Model("claude-model".into());
        }
        let lines = panel(
            &rounded,
            None,
            &looked(&[("claude1", Some(state))]),
            (80, &Glyphs::of(GlyphSet::Unicode), true),
            NOW,
            None,
        );
        let spans: Vec<_> = lines.iter().flat_map(|line| &line.spans).collect();
        let span = |text: &str| {
            spans
                .iter()
                .find(|span| span.text.trim() == text)
                .unwrap()
                .look
        };
        assert_eq!(span(shown), level.look(), "{value}");
        if !model_only {
            assert_eq!(span("89%"), Warning.look());
            assert_eq!(span(&"\u{28ff}".repeat(8)), Warning.look());
            assert_eq!(span(&"\u{28c0}".repeat(2)), Look::fg(Token::TextFaint));
        }
    }
    let (_, found) = &mockups()[1];
    let unexpired = listed(vec![claude("claude2", Health::SignedIn)], None);
    let unavailable = shown(&unexpired, None, found, 80);
    assert!(unavailable.contains("usage unavailable"), "{unavailable}");
    assert!(!unavailable.contains("sign-in expired"), "{unavailable}");
    let mut state = usage(Some(42.0), Some(18.0)).unwrap();
    for (window, left) in state
        .snapshot
        .as_mut()
        .unwrap()
        .windows
        .iter_mut()
        .zip([7800, 367200])
    {
        window.resets_at = Some(NOW + left);
    }
    let found = looked(&[("claude1", Some(state))]);
    for columns in [40, 80, 120] {
        for (now, reset, weekly) in [(NOW, "2h10m", "4d06h"), (NOW + 60, "2h09m", "4d05h")] {
            let shown = text(&panel(
                &rounded,
                None,
                &found,
                (columns, &Glyphs::of(GlyphSet::Unicode), true),
                now,
                None,
            ));
            assert!(shown.contains(reset), "{shown}");
            assert!(shown.contains(weekly), "{shown}");
            assert!(
                shown.lines().all(|line| line.chars().count() <= columns),
                "{shown}"
            );
        }
    }
}

#[test]
fn a_stale_reading_keeps_its_windows_with_its_age_and_shows_no_passed_reset() {
    let (accounts, _) = &mockups()[0];
    let mut stale = usage(Some(42.0), Some(18.0)).unwrap();
    stale.stale = true;
    for (window, left) in stale
        .snapshot
        .as_mut()
        .unwrap()
        .windows
        .iter_mut()
        .zip([-60, 367200])
    {
        window.observed_at = NOW - 7800;
        window.resets_at = Some(NOW + left);
    }
    let found = looked(&[
        ("claude1", Some(stale)),
        ("claude2", usage(Some(87.0), Some(64.0))),
    ]);
    for columns in [40, 80, 120] {
        let text = shown(accounts, None, &found, columns);
        assert!(!text.contains("usage unavailable"), "{text}");
        assert!(text.contains("42%") && text.contains("18%"), "{text}");
        assert_eq!(text.matches("read 2h10m ago").count(), 1, "{text}");
        assert_eq!(text.matches("resets in").count(), 1, "{text}");
        assert!(text.contains("4d06h"), "{text}");
    }
}

#[test]
fn a_name_that_is_no_account_lists_the_accounts() {
    assert_eq!(
        no_such_account("work", &example(), str::to_owned),
        "there's no account called work; yours are claude-subscription, claude-work, chatgpt, claude-api, claude-api-2 and claude-token"
    );
    assert_eq!(
        no_such_account("work", &Accounts::default(), str::to_owned),
        "there's no account called work; run wisp login to sign in"
    );
}

#[test]
fn a_long_name_takes_its_own_line_with_its_cells_under_it() {
    let long = "claude-a-very-long-account-name-";
    assert_eq!(long.len(), 32);
    let (short, found) = &mockups()[3];
    let mut accounts = short.clone();
    accounts.list[0].name = long.to_owned();
    let mut found = found.clone();
    found.insert(long.to_owned(), found["claude-personal"].clone());
    let without = listed(vec![claude("claude1", Health::SignedIn)], Some("claude1"));
    for width in [40, 80] {
        let text = shown(&accounts, None, &found, width);
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|line| line.contains(long)).unwrap();
        assert_eq!(
            lines[at].trim_matches(['\u{2502}', ' ']),
            format!("\u{25cf} {long}"),
            "{text}"
        );
        let under = lines[at + 1];
        assert!(
            under.starts_with(&format!("\u{2502}{}", " ".repeat(15))),
            "{text}"
        );
        assert!(under.contains("87%"), "{text}");
        let alone = shown(&without, None, &found, width);
        let mine = |text: &str| -> Vec<String> {
            text.lines()
                .skip_while(|line| !line.contains("claude1"))
                .take_while(|line| !line.starts_with('\u{2570}'))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(mine(&text), mine(&alone), "{text}");
        for line in &lines {
            assert!(line.chars().count() <= width, "{line}");
        }
    }
}

#[test]
fn a_locked_key_an_unset_variable_and_a_gateway_each_read_true() {
    let mut accounts = Accounts {
        list: vec![
            account(
                "locked",
                AccountKind::ClaudeApi,
                Held::Stored,
                Health::Unreadable,
            ),
            account(
                "shell",
                AccountKind::ClaudeApi,
                Held::Variable {
                    var: "WORK_KEY".to_owned(),
                    keys_file: false,
                },
                Health::Unset,
            ),
            account("gw", AccountKind::Gateway, Held::Stored, Health::SignedIn),
        ],
        ..Accounts::default()
    };
    accounts.list[2].host = Some("gw.example.com:8443".to_owned());
    let text = shown(&accounts, None, &Looked::new(), 80);
    assert!(text.contains("can't be read now"), "{text}");
    assert!(text.contains("WORK_KEY not set"), "{text}");
    assert!(text.contains("gw.example.com:8443"), "{text}");
    assert!(!text.contains("new key"), "{text}");
    assert!(!text.contains("wisp login locked"), "{text}");
    assert!(!text.contains("wisp login shell"), "{text}");
}

#[derive(Default)]
struct UsageReader(AtomicUsize, Option<PlanUsage>);

impl Provider for UsageReader {
    fn stream(
        &self,
        _: &wisp_core::provider::Request<'_>,
    ) -> futures::stream::BoxStream<
        'static,
        Result<wisp_core::provider::ProviderEvent, wisp_core::provider::ProviderError>,
    > {
        Box::pin(futures::stream::empty())
    }
    fn cache_prefix(&self, _: &wisp_core::provider::Request<'_>) -> Option<String> {
        None
    }
    fn plan_usage(
        &self,
    ) -> futures::future::BoxFuture<'static, Result<Option<PlanUsage>, PlanUsageError>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let reading = self.1.clone();
        Box::pin(async move {
            if let Some(reading) = reading {
                tokio::time::sleep(LOOKUP_LIMIT + Duration::from_secs(2)).await;
                Ok(Some(reading))
            } else {
                futures::future::pending().await
            }
        })
    }
    fn billing(&self) -> wisp_protocol::Billing {
        wisp_protocol::Billing::ChatGptPlan
    }
}

#[tokio::test(start_paused = true)]
async fn claude_is_asked_only_with_its_usage_on_and_a_stuck_lookup_ends_at_the_deadline() {
    let accounts = example();
    for (claude_usage, want) in [
        (false, vec!["chatgpt"]),
        (true, vec!["claude-subscription", "chatgpt"]),
    ] {
        let asked = Mutex::new(Vec::new());
        let never = Arc::new(UsageReader::default());
        let connect = |name: &str| {
            asked.lock().unwrap().push(name.to_owned());
            Some(never.clone() as Arc<dyn Provider>)
        };
        let deadline = tokio::time::Instant::now() + LOOKUP_LIMIT;
        let found = limits(
            &accounts,
            None,
            claude_usage,
            false,
            PlanUsageCache::default(),
            connect,
            deadline,
        )
        .await;
        assert_eq!(tokio::time::Instant::now(), deadline);
        assert_eq!(*asked.lock().unwrap(), want);
        assert_eq!(
            never.0.load(std::sync::atomic::Ordering::SeqCst),
            want.len()
        );
        assert!(found.values().all(Option::is_none), "{found:?}");
        let text = shown(&accounts, None, &found, 80);
        assert!(
            text.lines()
                .any(|line| line.contains("chatgpt") && line.contains("usage unavailable")),
            "{text}"
        );
        assert_eq!(
            text.matches("usage unavailable").count(),
            want.len(),
            "{text}"
        );
    }
    for (name, claude_usage) in [
        ("claude-api", true),
        ("claude-work", true),
        ("claude-subscription", false),
    ] {
        let found = limits(
            &accounts,
            Some(name),
            claude_usage,
            true,
            PlanUsageCache::default(),
            |_| panic!("ineligible accounts have no lookup"),
            tokio::time::Instant::now(),
        )
        .await;
        assert!(found.is_empty());
    }
    let unready = limits(
        &accounts,
        Some("chatgpt"),
        true,
        true,
        PlanUsageCache::default(),
        |_| None,
        tokio::time::Instant::now(),
    )
    .await;
    assert_eq!(unready, looked(&[("chatgpt", None)]));
    let folder = tempfile::tempdir().unwrap();
    let record = serde_json::json!({
        "reading": usage(Some(42.0), Some(18.0)).unwrap().snapshot,
        "observed": 1,
        "next_attempt": 0,
        "failures": 0,
        "failure": null,
        "checked": 1,
    });
    std::fs::write(folder.path().join("chatgpt.json"), record.to_string()).unwrap();
    let deadline = tokio::time::Instant::now() + LOOKUP_LIMIT;
    let stored = limits(
        &accounts,
        Some("chatgpt"),
        true,
        false,
        PlanUsageCache::shared(folder.path().to_path_buf()),
        |_| Some(Arc::new(UsageReader::default()) as Arc<dyn Provider>),
        deadline,
    )
    .await;
    assert_eq!(tokio::time::Instant::now(), deadline);
    let text = shown(&accounts, None, &stored, 80);
    assert!(text.contains("42%") && text.contains("read "), "{text}");
    assert!(!text.contains("usage unavailable"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn named_refresh_waits_past_the_automatic_deadline_and_shares_its_read() {
    let accounts = example();
    let folder = tempfile::tempdir().unwrap();
    let reading = usage(Some(42.5), None).unwrap().snapshot;
    for calls in [1, 0] {
        let reader = Arc::new(UsageReader(AtomicUsize::new(0), reading.clone()));
        let deadline = tokio::time::Instant::now() + LOOKUP_LIMIT;
        let found = limits(
            &accounts,
            Some("chatgpt"),
            true,
            true,
            PlanUsageCache::shared(folder.path().to_path_buf()),
            |name| {
                assert_eq!(name, "chatgpt");
                Some(reader.clone())
            },
            deadline,
        )
        .await;
        assert_eq!(found["chatgpt"].as_ref().unwrap().snapshot, reading);
        assert_eq!(reader.0.load(std::sync::atomic::Ordering::SeqCst), calls);
        assert_eq!(tokio::time::Instant::now() > deadline, calls == 1);
        assert!(folder.path().join("chatgpt.json").is_file());
    }
}

#[tokio::test]
async fn off_provider_accounts_keep_their_rows_and_fix_without_usage_or_sign_in_advice() {
    for (removed, health) in [
        (false, Health::SignedIn),
        (false, Health::Expired),
        (true, Health::SignedIn),
        (true, Health::Expired),
    ] {
        let reason = wisp_core::plugin::registry::off_words("gemini", removed);
        let fix = wisp_core::plugin::registry::provider_fix("gemini", removed);
        let mut subscription = account(
            "antigravity",
            AccountKind::Antigravity,
            Held::Subscription(SubscriptionProvider::Antigravity),
            health,
        );
        subscription.off = Some((reason.clone(), fix.clone()));
        let mut api = account("g1", AccountKind::GeminiApi, Held::Stored, Health::SignedIn);
        api.off = subscription.off.clone();
        let accounts = listed(vec![subscription, api], None);
        let found = limits(
            &accounts,
            Some("antigravity"),
            true,
            true,
            PlanUsageCache::default(),
            |_| panic!("off accounts have no lookup"),
            tokio::time::Instant::now() + LOOKUP_LIMIT,
        )
        .await;
        assert!(found.is_empty());
        for width in [40, 80, 120] {
            let shown = shown(&accounts, None, &found, width);
            for words in [&reason, &fix, "antigravity", "g1"] {
                assert!(shown.contains(words), "{shown}");
            }
            for gone in ["sign-in expired", "sign in", "model used"] {
                assert!(!shown.contains(gone), "{shown}");
            }
        }
    }
    let mut implicit = account(
        wisp_protocol::CLAUDE_API,
        AccountKind::ClaudeApi,
        Held::Variable {
            var: "ANTHROPIC_API_KEY".into(),
            keys_file: true,
        },
        Health::SignedIn,
    );
    let provider = wisp_core::endpoints::ProviderKind::IMPLICIT.as_str();
    implicit.off = Some((
        wisp_core::plugin::registry::off_words(provider, false),
        wisp_core::plugin::registry::provider_fix(provider, false),
    ));
    let accounts = listed(vec![implicit], None);
    let shown = shown(&accounts, None, &Looked::new(), 120);
    assert!(shown.contains(wisp_protocol::CLAUDE_API), "{shown}");
    assert!(shown.contains(&format!("{provider} is off")), "{shown}");
}
