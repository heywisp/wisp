use futures::executor::block_on;
use wisp_plugin_api::host::Instant;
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
    let plugin = (bundled().instantiate)(Arc::new(FakeHost {
        usage,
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
    let accounts = vec![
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
    assert_eq!(
        page.blocks.last(),
        Some(&line("5-hour  unknown, resets in 10m00s", Tone::Muted)),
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
            line("sign-in expired", Tone::Muted),
            line("/login --name expired", Tone::Muted),
            line("(not shown)", Tone::Text),
            line("sign-in expired", Tone::Muted),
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
                vec![text(format!("resets in {reset}"), Tone::Muted)]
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
