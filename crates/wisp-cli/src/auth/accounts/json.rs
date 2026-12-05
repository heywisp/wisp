use std::path::Path;

use serde::Serialize;
use wisp_core::plan_usage::PlanUsageCache;
use wisp_core::secrets::scrub_field;
use wisp_core::session::Redactions;
use wisp_protocol::plan_usage::{PlanUsageError, UsageState};
use wisp_protocol::shown_text;
use wisp_render::chrome::account::{AccountKind, AccountState};
use wisp_render::chrome::accounts::{AccountRow, Cells, grouped_rows, visible_windows};

use super::Looked;

#[derive(Serialize)]
struct Status {
    accounts: Vec<Account>,
}

#[derive(Serialize)]
struct Account {
    name: String,
    kind: &'static str,
    billing: &'static str,
    starts_new_chats: bool,
    needs: Option<String>,
    fix: Option<String>,
    usage: Option<Usage>,
}

#[derive(Serialize)]
struct Usage {
    read_at: Option<i64>,
    stale: bool,
    error: Option<String>,
    retry_at: Option<i64>,
    windows: Vec<Window>,
}

#[derive(Serialize)]
struct Window {
    key: String,
    label: String,
    used_percent: Option<f64>,
    resets_at: Option<i64>,
}

pub(super) fn status_line(
    rows: &[AccountRow<'_>],
    looked: &Looked,
    cache: &PlanUsageCache,
    home: Option<&Path>,
    held: &Redactions,
) -> Result<String, String> {
    let shown = |text: &str| scrub_field(shown_text(text), home, held);
    let accounts = grouped_rows(rows)
        .flat_map(|group| group.standard.into_iter().chain(group.model_only))
        .map(|row| {
            let name = shown(row.name);
            let (needs, fix, usage) = match &row.cells {
                Cells::Blank => (None, None, None),
                Cells::Needs { words, fix } => {
                    let fix = fix.as_deref().map(|text| {
                        if name == row.name {
                            shown(text)
                        } else {
                            shown(&text.replace(row.name, &name))
                        }
                    });
                    (Some(shown(words)), fix, None)
                }
                Cells::Usage(_) | Cells::Unavailable => (
                    None,
                    None,
                    Some(usage(
                        row,
                        looked.get(row.name).and_then(Option::as_ref),
                        cache,
                        shown,
                    )),
                ),
            };
            Account {
                name,
                kind: kind(row.kind),
                billing: if row.kind.billing() == AccountState::Subscription {
                    "subscription"
                } else {
                    "api"
                },
                starts_new_chats: row.starts,
                needs,
                fix,
                usage,
            }
        })
        .collect();
    serde_json::to_string(&Status { accounts }).map_err(|error| error.to_string())
}

fn usage(
    row: &AccountRow<'_>,
    looked: Option<&UsageState>,
    cache: &PlanUsageCache,
    shown: impl Fn(&str) -> String,
) -> Usage {
    let read_at = match row.cells {
        Cells::Usage(snapshot) => snapshot
            .windows
            .iter()
            .map(|window| window.observed_at)
            .max(),
        _ => None,
    };
    let error = looked
        .and_then(|state| state.error)
        .or_else(|| cache.lookup_failure(row.name))
        .filter(|error| {
            !matches!(
                error,
                PlanUsageError::Disabled | PlanUsageError::Unsupported
            )
        });
    let retry_at = match error {
        Some(PlanUsageError::Throttled { retry_at }) => retry_at,
        _ => None,
    };
    let error = error.and_then(|error| {
        let value = serde_json::to_value(error).ok()?;
        value.get("kind")?.as_str().map(str::to_owned)
    });
    Usage {
        read_at,
        stale: looked.is_none_or(|state| state.stale),
        error,
        retry_at,
        windows: visible_windows(row)
            .into_iter()
            .map(|window| Window {
                key: shown(&window.key),
                label: shown(&window.label),
                used_percent: window.used_percent.map(|percent| percent.value()),
                resets_at: window.resets_at,
            })
            .collect(),
    }
}

fn kind(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::ClaudeSubscription => "claude_subscription",
        AccountKind::ChatGpt => "chatgpt",
        AccountKind::Antigravity => "antigravity",
        AccountKind::ClaudeApi => "claude_api",
        AccountKind::OpenAiApi => "openai_api",
        AccountKind::GeminiApi => "gemini_api",
        AccountKind::Gateway => "gateway",
    }
}
