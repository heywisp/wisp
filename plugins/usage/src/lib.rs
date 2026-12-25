use std::sync::Arc;

use wisp_plugin_api::config::LimitWindow;
use wisp_plugin_api::host::Host;
use wisp_plugin_api::slots::{Block, Content, Gauge, SlotView, Span, TextSpan, Tone};
use wisp_plugin_api::usage::{AccountUsage, UsageState};
use wisp_plugin_api::{BoxFuture, Bundled, Plugin};
use wisp_tool_text::config::{
    LIMIT_REACHED, RESET_IN, RETRY_IN, SIGN_IN_EXPIRED, UNKNOWN_USAGE, read_ago, reset_time,
};
use wisp_tool_text::usage::{
    CHECKING, NO_LIMITS, OVER_FROM_PERCENT, REOPEN_TO_RETRY, RESET_SINCE, THIS_CHAT,
    USAGE_UNAVAILABLE, WARNING_FROM_PERCENT, login_again, reset_since,
};

pub const MANIFEST: &str = include_str!("../wisp-plugin.toml");

pub fn bundled() -> Bundled {
    Bundled {
        manifest: MANIFEST,
        instantiate,
    }
}

fn instantiate(host: Arc<dyn Host>) -> Arc<dyn Plugin> {
    Arc::new(Usage { host })
}

struct Usage {
    host: Arc<dyn Host>,
}

impl Plugin for Usage {
    fn render_slot<'a>(
        &'a self,
        _name: &'a str,
        view: SlotView,
    ) -> BoxFuture<'a, Result<Content, String>> {
        let now = self.host.now().seconds;
        let content = match view {
            SlotView::Panel => content(self.host.usage().accounts(), now),
            SlotView::Page => page::content(self.host.usage().spend(), now),
        };
        Box::pin(async move { Ok(content) })
    }
}

fn text(value: impl Into<String>, tone: Tone) -> Span {
    Span::Text(TextSpan {
        text: value.into(),
        tone,
        bold: false,
    })
}

fn line(value: impl Into<String>, tone: Tone) -> Block {
    Block::Line(vec![text(value, tone)])
}

fn content(mut accounts: Vec<AccountUsage>, now: i64) -> Content {
    accounts.retain(|a| a.state != UsageState::Off);
    accounts.sort_by_key(|a| !a.yours);
    let note = age(accounts.iter(), now);
    let mut blocks = Vec::new();
    for account in accounts {
        account_blocks(&account, now, SlotView::Panel, &mut blocks);
    }
    Content { note, blocks }
}

fn age<'a>(accounts: impl Iterator<Item = &'a AccountUsage>, now: i64) -> Vec<Span> {
    let oldest = accounts
        .filter(|a| a.state == UsageState::Stale)
        .flat_map(|a| a.windows.iter().map(|w| w.observed_at));
    read_ago(oldest, now)
        .map(|age| text(age, Tone::Muted))
        .into_iter()
        .collect()
}

fn account_blocks(account: &AccountUsage, now: i64, view: SlotView, blocks: &mut Vec<Block>) {
    heading(
        &account.name,
        account.yours,
        account.state == UsageState::Stale,
        blocks,
    );
    limit_blocks(account, now, view, blocks);
}

fn heading(label: &str, yours: bool, stale: bool, blocks: &mut Vec<Block>) {
    let mut name = vec![text(label, if stale { Tone::Faint } else { Tone::Text })];
    if yours {
        name.push(text(format!("   {THIS_CHAT}"), Tone::Muted));
    }
    blocks.push(Block::Line(name));
}

fn limit_blocks(account: &AccountUsage, now: i64, view: SlotView, blocks: &mut Vec<Block>) {
    match account.state {
        UsageState::SignedOut => {
            blocks.push(line(SIGN_IN_EXPIRED, Tone::Error));
            if !account.name.starts_with('(') {
                blocks.push(line(login_again(&account.name), Tone::Accent));
            }
        }
        UsageState::Unavailable if account.reason.is_some() => {
            blocks.extend(account.reason.iter().map(|r| line(r, Tone::Muted)));
            if account.retry {
                blocks.push(line(REOPEN_TO_RETRY, Tone::Accent));
            }
        }
        UsageState::Unavailable | UsageState::Unknown => {
            let mut state = USAGE_UNAVAILABLE.to_owned();
            if let Some(wait) = reset_time(account.retry_at, now) {
                state.push_str(RETRY_IN);
                state.push_str(&wait);
            }
            blocks.push(line(state, Tone::Muted));
        }
        UsageState::Checking => blocks.push(line(CHECKING, Tone::Muted)),
        UsageState::Ok | UsageState::Stale => {
            if account.limited {
                blocks.push(line(LIMIT_REACHED, Tone::Error));
            } else if account.windows.is_empty() {
                blocks.push(line(NO_LIMITS, Tone::Muted));
            }
            blocks.extend(
                account
                    .windows
                    .iter()
                    .map(|w| window(w, account.state == UsageState::Stale, now, view)),
            );
        }
        UsageState::Off => {}
    }
}

fn window(window: &LimitWindow, stale: bool, now: i64, view: SlotView) -> Block {
    let label = &window.label;
    if reset_since(window.resets_at, now) {
        return line(format!("{label}  {RESET_SINCE}"), Tone::Muted);
    }
    let reset = (view == SlotView::Page)
        .then(|| reset_time(window.resets_at, now))
        .flatten();
    let Some(percent) = window.used_percent else {
        let mut unknown = format!("{label}  {UNKNOWN_USAGE}");
        if let Some(reset) = reset {
            unknown.push_str(RESET_IN);
            unknown.push_str(&reset);
        }
        return line(unknown, Tone::Muted);
    };
    let percent = percent as u64;
    let tone = tone(percent, stale);
    Block::Gauge(Gauge {
        label: label.clone(),
        value: percent,
        max: 100,
        tone,
        note: reset
            .map(|reset| {
                text(
                    format!("{}{reset}", RESET_IN.trim_start_matches(", ")),
                    tone,
                )
            })
            .into_iter()
            .collect(),
    })
}

fn tone(percent: u64, stale: bool) -> Tone {
    if stale || percent < WARNING_FROM_PERCENT {
        Tone::Faint
    } else if percent < OVER_FROM_PERCENT {
        Tone::Text
    } else {
        Tone::Error
    }
}

mod page;

#[cfg(test)]
mod tests;
