use jiff::civil::Date;
use wisp_plugin_api::slots::{Block, Content, Row, SlotView, Span, Tone, UsdSpan};
use wisp_plugin_api::usage::{AccountSpend, Amount, Ledger, Spending, UsageState};
use wisp_tool_text::usage::{
    API_EQUIVALENT, CHAT_SPEND, NO_USAGE, NOT_PRICED, SPENT, TODAY, YESTERDAY, all_chats,
};

use super::{age, heading, limit_blocks, line, text};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Api,
    Subscription,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Api => SPENT,
            Self::Subscription => API_EQUIVALENT,
        }
    }

    fn micros(self, amount: Amount) -> Option<u64> {
        match self {
            Self::Api => Some(
                amount
                    .micros
                    .saturating_sub(amount.subscription_micros.unwrap_or(0)),
            ),
            Self::Subscription => amount.subscription_micros,
        }
    }

    fn row(self, label: impl Into<String>, amount: Amount) -> Option<Row> {
        Some(row(
            label,
            Span::Usd(UsdSpan {
                micros: self.micros(amount)?,
                at_least: amount.at_least,
                tone: Tone::Text,
            }),
        ))
    }
}

const DAY_ROWS: usize = 7;
const KINDS: [Kind; 2] = [Kind::Api, Kind::Subscription];

pub(super) fn content(spending: Option<Spending>, now: i64) -> Content {
    let empty = || Content {
        note: vec![],
        blocks: vec![line(NO_USAGE, Tone::Muted)],
    };
    let Some(mut spending) = spending else {
        return empty();
    };
    spending.accounts.sort_by_key(|account| !account.yours);
    let note = age(
        spending
            .accounts
            .iter()
            .filter_map(|account| account.usage.as_ref()),
        now,
    );
    let mut blocks = vec![];
    let window = spending.ledger.as_ref().map(window_label);
    for account in &spending.accounts {
        separate(&mut blocks);
        let stale = account
            .usage
            .as_ref()
            .is_some_and(|usage| usage.state == UsageState::Stale);
        heading(&account.name, account.yours, stale, &mut blocks);
        if let Some(usage) = &account.usage {
            limit_blocks(usage, now, SlotView::Page, &mut blocks);
        }
        blocks.push(Block::Rows(account_rows(account, window.as_deref())));
    }
    for kind in KINDS {
        if shows_kind(kind, &spending) {
            let mut rows: Vec<_> = kind.row(CHAT_SPEND, spending.chat).into_iter().collect();
            if let Some((ledger, label)) = spending.ledger.as_ref().zip(window.as_deref()) {
                rows.extend(
                    ledger
                        .days
                        .iter()
                        .take(DAY_ROWS)
                        .enumerate()
                        .filter_map(|(i, day)| kind.row(day_label(i, &day.day), day.total)),
                );
                rows.extend(kind.row(label, ledger.window));
            }
            if !rows.is_empty() {
                separate(&mut blocks);
                blocks.push(line(kind.label(), Tone::Text));
                blocks.push(Block::Rows(rows));
            }
        }
    }
    if blocks.is_empty() {
        empty()
    } else {
        Content { note, blocks }
    }
}

fn separate(blocks: &mut Vec<Block>) {
    if !blocks.is_empty() {
        blocks.push(line(" ", Tone::Text));
    }
}

fn account_kind(account: &AccountSpend) -> Kind {
    if account.usage.is_some() {
        Kind::Subscription
    } else {
        Kind::Api
    }
}

fn portions(kind: Kind, amount: Amount) -> impl Iterator<Item = Kind> {
    KINDS
        .into_iter()
        .filter(move |part| match amount.subscription_micros {
            None => *part == Kind::Api,
            Some(_) => *part == kind || part.micros(amount).is_some_and(|micros| micros > 0),
        })
}

fn account_rows(account: &AccountSpend, label: Option<&str>) -> Vec<Row> {
    let kind = account_kind(account);
    let mut rows = vec![];
    let today = all_chats(TODAY);
    let historical = [
        (account.today, Some(today.as_str())),
        (account.window, label),
    ];
    if !account.priced && account.chat.micros == 0 {
        rows.push(row(SPENT, text(NOT_PRICED, Tone::Muted)));
        if !historical
            .iter()
            .any(|(amount, _)| amount.is_some_and(|amount| amount.micros > 0))
        {
            return rows;
        }
    } else {
        let chat = Amount {
            at_least: account.chat.at_least || !account.priced,
            ..account.chat
        };
        rows.extend(portions(kind, chat).filter_map(|part| part.row(part.label(), chat)));
    }
    for (amount, key) in historical {
        if let Some((amount, key)) = amount.zip(key) {
            rows.extend(portions(kind, amount).filter_map(|part| part.row(key, amount)));
        }
    }
    rows
}

fn shows_kind(kind: Kind, spending: &Spending) -> bool {
    let shows = |amount: Amount| {
        (kind == Kind::Api && amount.subscription_micros.is_none())
            || kind.micros(amount).is_some_and(|micros| micros > 0)
    };
    shows(spending.chat)
        || spending.accounts.iter().any(|a| {
            kind == account_kind(a)
                || shows(a.chat)
                || a.today.is_some_and(shows)
                || a.window.is_some_and(shows)
        })
        || spending.ledger.as_ref().is_some_and(|ledger| {
            shows(ledger.window)
                || ledger
                    .days
                    .iter()
                    .take(DAY_ROWS)
                    .any(|day| shows(day.total))
        })
}

fn row(key: impl Into<String>, value: Span) -> Row {
    Row {
        key: key.into(),
        value: vec![value],
    }
}

fn date_label(day: &str, format: &str) -> String {
    day.parse::<Date>()
        .map(|date| date.strftime(format).to_string())
        .unwrap_or_else(|_| day.to_owned())
}

fn day_label(index: usize, day: &str) -> String {
    match index {
        0 => all_chats(TODAY),
        1 => YESTERDAY.to_owned(),
        _ => date_label(day, "%a"),
    }
}

fn window_label(ledger: &Ledger) -> String {
    ledger.since.as_ref().map_or_else(
        || all_chats(format_args!("{} days", ledger.days.len())),
        |day| all_chats(format_args!("Since {}", date_label(day, "%-d %b"))),
    )
}
