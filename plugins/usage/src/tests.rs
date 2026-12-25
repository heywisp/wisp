use futures::executor::block_on;
use wisp_plugin_api::host::Instant;
use wisp_plugin_api::slots::{Row, UsdSpan};
use wisp_plugin_api::usage::{AccountSpend, Amount, Ledger, SpendDay, Spending};
use wisp_plugin_testkit::host::FakeHost;

use super::*;

const NOW: i64 = 1_800_000_000;

fn account(name: &str, state: UsageState) -> AccountUsage {
    AccountUsage {
        name: name.into(),
        yours: false,
        state,
        limited: false,
        retry_at: None,
        reason: None,
        retry: false,
        windows: Vec::new(),
    }
}

fn reading(label: &str, used_percent: Option<f64>, resets_at: i64) -> LimitWindow {
    LimitWindow {
        label: label.into(),
        used_percent,
        resets_at: Some(resets_at),
        observed_at: NOW - 10,
    }
}

fn render(usage: Vec<AccountUsage>, view: SlotView) -> Content {
    let accounts = usage
        .iter()
        .cloned()
        .map(|usage| AccountSpend {
            name: usage.name.clone(),
            yours: usage.yours,
            usage: Some(usage),
            ..billed("")
        })
        .collect();
    let spending = Some(Spending {
        accounts,
        chat: cash(0, Some(0), false),
        ledger: None,
    });
    let plugin = (bundled().instantiate)(Arc::new(FakeHost {
        usage,
        spending,
        now: Some(Arc::new(|| Instant {
            seconds: NOW,
            nanos: 0,
        })),
        ..FakeHost::default()
    }));
    block_on(plugin.render_slot("limits", view)).unwrap()
}

#[test]
fn this_chat_comes_first_and_gauges_use_the_usage_tones() {
    let mut other = account("other", UsageState::Ok);
    other.windows = vec![reading("Weekly", Some(90.0), NOW + 600)];
    let mut active = account("active", UsageState::Ok);
    active.yours = true;
    active.windows = vec![
        reading("5-hour", Some(74.9), NOW + 600),
        reading("Weekly", Some(75.0), NOW + 600),
    ];
    let content = render(vec![other, active], SlotView::Panel);
    assert!(content.note.is_empty());
    assert_eq!(
        content.blocks[0],
        Block::Line(vec![
            text("active", Tone::Text),
            text("   this chat", Tone::Muted),
        ]),
    );
    assert_eq!(content.blocks[3], line("other", Tone::Text));
    let bars: Vec<_> = content
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Gauge(gauge) => Some((gauge.value, gauge.tone, gauge.note.is_empty())),
            _ => None,
        })
        .collect();
    assert_eq!(
        bars,
        [
            (74, Tone::Faint, true),
            (75, Tone::Text, true),
            (90, Tone::Error, true)
        ],
    );
}

#[test]
fn unread_states_and_missing_windows_show_what_is_known() {
    let mut unavailable = account("second", UsageState::Unavailable);
    unavailable.retry_at = Some(NOW + 720);
    let mut missing = account("partial", UsageState::Ok);
    missing.windows = vec![reading("5-hour", None, NOW + 600)];
    let mut unset = account("work", UsageState::Unavailable);
    unset.reason = Some("WORK_KEY is not set".into());
    let mut silent = account("keychain", UsageState::Unavailable);
    silent.reason = Some("the keychain didn't answer".into());
    silent.retry = true;
    let accounts = vec![
        unset,
        silent,
        unavailable,
        account("claude", UsageState::Checking),
        account("undecided", UsageState::Unknown),
        account("unsupported", UsageState::Off),
        account("empty", UsageState::Ok),
        missing,
    ];
    let panel = render(accounts.clone(), SlotView::Panel);
    assert_eq!(
        panel.blocks,
        [
            line("work", Tone::Text),
            line("WORK_KEY is not set", Tone::Muted),
            line("keychain", Tone::Text),
            line("the keychain didn't answer", Tone::Muted),
            line("reopen /usage to try again", Tone::Accent),
            line("second", Tone::Text),
            line("usage unavailable, retry in 12m00s", Tone::Muted),
            line("claude", Tone::Text),
            line("checking", Tone::Muted),
            line("undecided", Tone::Text),
            line("usage unavailable", Tone::Muted),
            line("empty", Tone::Text),
            line("no limits reported", Tone::Muted),
            line("partial", Tone::Text),
            line("5-hour  unknown", Tone::Muted),
        ],
    );
    let page = render(accounts, SlotView::Page);
    let partial = page
        .blocks
        .iter()
        .position(|block| *block == line("partial", Tone::Text))
        .unwrap();
    assert_eq!(
        page.blocks[partial + 1],
        line("5-hour  unknown, resets in 10m00s", Tone::Muted),
    );
    let hidden = render(
        vec![account("unsupported", UsageState::Off)],
        SlotView::Panel,
    );
    assert_eq!(hidden, Content::default());
}

#[test]
fn sign_in_only_names_an_account_the_kernel_shows() {
    let content = render(
        vec![
            account("expired", UsageState::SignedOut),
            account("(not shown)", UsageState::SignedOut),
        ],
        SlotView::Panel,
    );
    assert_eq!(
        content.blocks,
        [
            line("expired", Tone::Text),
            line("sign-in expired", Tone::Error),
            line("/login --name expired", Tone::Accent),
            line("(not shown)", Tone::Text),
            line("sign-in expired", Tone::Error),
        ],
    );
}

#[test]
fn an_account_limit_has_no_reset_time_but_page_windows_keep_theirs() {
    let mut limited = account("limited", UsageState::Ok);
    limited.limited = true;
    limited.windows = vec![
        reading("5-hour", Some(100.0), NOW + 600),
        reading("Weekly", Some(100.0), NOW + 6 * 86_400),
        reading("Other", None, NOW),
    ];
    for view in [SlotView::Panel, SlotView::Page] {
        let content = render(vec![limited.clone()], view);
        assert_eq!(content.blocks[1], line("limit reached", Tone::Error));
        for (block, reset) in content.blocks[2..4].iter().zip(["10m00s", "6d00h"]) {
            let Block::Gauge(gauge) = block else {
                panic!("expected a gauge")
            };
            let note = if view == SlotView::Page {
                vec![text(format!("resets in {reset}"), Tone::Error)]
            } else {
                vec![]
            };
            assert_eq!(gauge.note, note);
            assert_eq!(gauge.value, 100);
        }
        assert_eq!(content.blocks[4], line("Other  reset since", Tone::Muted));
    }
    limited.windows.clear();
    assert_eq!(
        render(vec![limited], SlotView::Panel).blocks[1..],
        [line("limit reached", Tone::Error)],
    );
}

#[test]
fn stale_names_and_bars_are_faint_and_only_stale_windows_count_for_age() {
    let empty = account("empty", UsageState::Stale);
    let mut fresh = account("fresh", UsageState::Ok);
    fresh.windows = vec![reading("Weekly", Some(95.0), NOW + 600)];
    fresh.windows[0].observed_at = NOW - 2000;
    assert!(
        render(vec![empty.clone(), fresh.clone()], SlotView::Panel)
            .note
            .is_empty()
    );
    let mut stale = account("old", UsageState::Stale);
    stale.windows = vec![
        reading("5-hour", Some(95.0), NOW - 1),
        reading("Weekly", Some(95.0), NOW + 600),
    ];
    stale.windows[1].observed_at = NOW - 980;
    let content = render(vec![stale, empty, fresh], SlotView::Panel);
    assert_eq!(content.note, [text("read 16m20s ago", Tone::Muted)]);
    assert_eq!(content.blocks[0], line("old", Tone::Faint));
    assert_eq!(content.blocks[1], line("5-hour  reset since", Tone::Muted));
    assert!(matches!(&content.blocks[2], Block::Gauge(g) if g.tone == Tone::Faint));
}

fn cash(micros: u64, subscription_micros: Option<u64>, at_least: bool) -> Amount {
    Amount {
        micros,
        subscription_micros,
        at_least,
    }
}

fn billed(name: &str) -> AccountSpend {
    AccountSpend {
        name: name.into(),
        yours: false,
        priced: true,
        usage: None,
        chat: cash(0, Some(0), false),
        today: None,
        window: None,
    }
}

fn money(key: &str, micros: u64, at_least: bool) -> Row {
    Row {
        key: key.to_owned(),
        value: vec![Span::Usd(UsdSpan {
            micros,
            at_least,
            tone: Tone::Text,
        })],
    }
}

fn rows(content: &Content) -> Vec<&[Row]> {
    content
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Rows(rows) => Some(rows.as_slice()),
            _ => None,
        })
        .collect()
}

#[test]
fn page_keeps_separate_and_unknown_splits_and_lower_bounds_in_account_order() {
    let disabled = account("disabled", UsageState::Off);
    let view = page::content(
        Some(Spending {
            accounts: vec![
                AccountSpend {
                    chat: cash(40, None, false),
                    ..billed("api")
                },
                AccountSpend {
                    yours: true,
                    usage: Some(disabled),
                    chat: cash(50, Some(30), true),
                    ..billed("disabled")
                },
                AccountSpend {
                    priced: false,
                    ..billed("unpriced")
                },
            ],
            chat: cash(90, None, true),
            ledger: None,
        }),
        NOW,
    );
    assert_eq!(
        view.blocks[0],
        Block::Line(vec![
            text("disabled", Tone::Text),
            text("   this chat", Tone::Muted)
        ])
    );
    let rows = rows(&view);
    assert_eq!(
        rows[0],
        [money("Spent", 20, true), money("API equivalent", 30, true)]
    );
    assert_eq!(rows[1], [money("Spent", 40, false)]);
    assert_eq!(
        rows[2],
        [Row {
            key: "Spent".into(),
            value: vec![text("not priced", Tone::Muted)]
        }]
    );
    assert_eq!(rows[3], [money("This chat", 90, true)]);
    assert_eq!(
        page::content(None, NOW).blocks,
        [line("no subscription usage to show", Tone::Muted)]
    );
}

#[test]
fn page_keeps_day_and_window_totals_and_spend_from_removed_accounts() {
    let ledger = Ledger {
        days: ["2026-11-14", "2026-11-13", "2026-11-12"]
            .into_iter()
            .map(|day| SpendDay {
                day: day.into(),
                total: cash(7, Some(0), false),
            })
            .collect(),
        window: cash(21, Some(0), true),
        since: Some("2026-11-12".into()),
    };
    let mut spend = Spending {
        accounts: vec![AccountSpend {
            priced: false,
            today: Some(cash(0, Some(0), false)),
            window: Some(cash(4, Some(0), true)),
            ..billed("api")
        }],
        chat: cash(11, Some(11), false),
        ledger: Some(ledger),
    };
    let view = page::content(Some(spend.clone()), NOW);
    let groups = rows(&view);
    assert_eq!(groups[0][0].value, [text("not priced", Tone::Muted)]);
    assert_eq!(groups[0][2], money("Since 12 Nov, all chats", 4, true));
    assert_eq!(
        groups[1],
        [
            money("This chat", 0, false),
            money("Today, all chats", 7, false),
            money("Yesterday", 7, false),
            money("Thu", 7, false),
            money("Since 12 Nov, all chats", 21, true)
        ]
    );
    assert_eq!(groups[2][0], money("This chat", 11, false));
    for len in [15, 30] {
        let ledger = spend.ledger.as_mut().unwrap();
        ledger.since = None;
        ledger.days.resize(len, ledger.days[0].clone());
        let view = page::content(Some(spend.clone()), NOW);
        let groups = rows(&view);
        assert_eq!(groups[1].len(), 9);
        assert_eq!(
            groups[1].last().unwrap().key,
            format!("{len} days, all chats")
        );
    }
    spend.chat = cash(0, Some(0), false);
    for index in [7, 6] {
        spend.ledger.as_mut().unwrap().days[index].total = cash(7, Some(7), false);
        let view = page::content(Some(spend.clone()), NOW);
        assert_eq!(rows(&view).len(), if index == 7 { 2 } else { 3 });
    }
    assert!(MANIFEST.contains("\"after-response\", \"agent-state\""));
}
