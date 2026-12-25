use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wisp_plugin_api::config::{AccountList, AccountRow, LimitWindow, Limits, SignIn};
use wisp_plugin_api::usage::{AccountUsage, UsageState as State};
use wisp_protocol::RequestId;
use wisp_protocol::plan_usage::{Availability, PlanUsageError, UsageState};
use wisp_protocol::settings::mask_account;
use wisp_protocol::subscription_auth::{
    AuthCommand, AuthEvent, AuthOutcome, LocalState, SubscriptionEndpoint,
};
use wisp_tool_text::config::CHECKING_NOW;

use crate::agents::endpoints;
use crate::clock::Clock;
use crate::endpoints::host::EndpointHost;
use crate::oauth::AuthError;
use crate::plan_usage::{Generation, PlanUsageCache};
use crate::secrets::keyring::KeyringError;
use crate::session::{self, RedactionKind, Redactions};

pub(crate) const SIGN_IN_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub(crate) struct SubscriptionUsage {
    pub(crate) off: bool,
    pub(crate) refresh: Option<Generation>,
}

pub(crate) struct AccountsView {
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) rows: Vec<(AccountRow, Option<SubscriptionUsage>)>,
    pub(crate) auth: Option<Arc<dyn EndpointHost>>,
    pub(crate) cache: PlanUsageCache,
    pub(crate) clock: Arc<dyn Clock>,
}

fn masked(text: &str, held: &Redactions) -> String {
    let mut text = text.to_owned();
    mask_account(&mut text, &|text| {
        held.has_match(text, RedactionKind::LogOnly)
    });
    text
}

pub(super) fn shown_name(name: &str, held: &Redactions) -> String {
    endpoints::plain(&masked(name, held)).to_owned()
}

fn rereadable(reason: &str) -> bool {
    [
        KeyringError::TimedOut.to_string(),
        KeyringError::Locked.to_string(),
        KeyringError::BusSilent.to_string(),
        AuthError::Keychain.to_string(),
    ]
    .iter()
    .any(|text| text == reason)
}

pub(crate) fn sign_in(state: LocalState) -> SignIn {
    match state {
        LocalState::Working => SignIn::Working,
        LocalState::Expired => SignIn::Expired,
        LocalState::Refreshable => SignIn::Refreshable,
        LocalState::Unavailable => SignIn::Unavailable,
        LocalState::SetupTokenExpiryUnknown => SignIn::ExpiryUnknown,
    }
}

fn limits(state: Option<UsageState>, usage_off: bool, held: &Redactions) -> Limits {
    if usage_off {
        return Limits {
            problem: Some(PlanUsageError::Disabled.to_string()),
            ..Limits::default()
        };
    }
    let Some(state) = state else {
        return Limits::default();
    };
    let (windows, limited) = state
        .snapshot
        .map_or_else(Default::default, |mut snapshot| {
            snapshot
                .windows
                .sort_by(|a, b| (a.duration_seconds, &a.key).cmp(&(b.duration_seconds, &b.key)));
            (
                snapshot
                    .windows
                    .into_iter()
                    .filter(|window| !session::held_window(window, held, RedactionKind::LogOnly))
                    .map(|window| LimitWindow {
                        label: window.label,
                        used_percent: window.used_percent.map(|p| p.value()),
                        resets_at: window.resets_at,
                        observed_at: window.observed_at,
                    })
                    .collect(),
                snapshot.availability == Some(Availability::Limited),
            )
        });
    Limits {
        windows,
        limited,
        problem: if state.loading {
            Some(CHECKING_NOW.to_owned())
        } else {
            state.error.map(|error| error.to_string())
        },
    }
}

async fn signed_in(
    host: Arc<dyn EndpointHost>,
    cancel: &CancellationToken,
) -> Vec<SubscriptionEndpoint> {
    let read = tokio::spawn(async move {
        host.auth(AuthCommand::Status {
            request: RequestId(0),
            alias: None,
        })
        .await
    });
    tokio::select! {
        answered = tokio::time::timeout(SIGN_IN_WAIT, read) => match answered {
            Ok(Ok(AuthEvent { outcome: AuthOutcome::Status { endpoints }, .. })) => endpoints,
            _ => Vec::new(),
        },
        () = cancel.cancelled() => Vec::new(),
    }
}

impl AccountsView {
    pub(crate) async fn list(&self, cancel: &CancellationToken) -> AccountList {
        let subscribed = self.rows.iter().any(|(_, usage)| usage.is_some());
        let endpoints = match &self.auth {
            Some(host) if subscribed => signed_in(host.clone(), cancel).await,
            _ => Vec::new(),
        };
        let now = self.clock.now().as_second();
        let readings: Vec<_> = self
            .rows
            .iter()
            .map(|(row, usage)| {
                let usage = usage.filter(|usage| !usage.off)?;
                let reading = self.cache.state(&row.name, now);
                if let Some(generation) = usage.refresh
                    && self.cache.ask(&row.name, generation, self.clock.clone())
                {
                    self.cache.cached(&row.name, now)
                } else {
                    reading
                }
            })
            .collect();
        let held = session::held();
        AccountList {
            model: self.model.clone(),
            effort: self.effort.clone(),
            rows: self
                .rows
                .iter()
                .zip(readings)
                .map(|((row, usage), reading)| AccountRow {
                    name: endpoints::plain(&row.name).to_owned(),
                    sign_in: endpoints
                        .iter()
                        .find(|endpoint| endpoint.alias == row.name)
                        .map(|endpoint| sign_in(endpoint.state)),
                    limits: usage.map(|usage| limits(reading, usage.off, &held)),
                    ..row.clone()
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UsageAccount {
    pub name: String,
    pub yours: bool,
    pub off: bool,
    pub expired: bool,
    pub unavailable: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AccountBasis {
    pub name: String,
    pub yours: bool,
    pub priced: bool,
    pub usage: Option<UsageAccount>,
}

pub(crate) fn state_of(account: &UsageAccount, state: Option<&UsageState>) -> State {
    let error = state.and_then(|s| s.error);
    if account.off
        || matches!(
            error,
            Some(PlanUsageError::Disabled | PlanUsageError::Unsupported)
        )
    {
        State::Off
    } else if account.expired
        || matches!(
            error,
            Some(PlanUsageError::AuthenticationRequired | PlanUsageError::ScopeRequired)
        )
    {
        State::SignedOut
    } else if account.unavailable.is_some()
        || state.is_none_or(|s| {
            (s.snapshot.is_none() && (s.error.is_some() || !s.loading))
                || s.error.is_some_and(PlanUsageError::needs_user)
        })
    {
        State::Unavailable
    } else if state.is_some_and(|s| s.snapshot.is_none()) {
        State::Checking
    } else if state.is_some_and(|s| s.stale) {
        State::Stale
    } else {
        State::Ok
    }
}

pub(super) fn usage(
    account: &UsageAccount,
    cache: &PlanUsageCache,
    now: i64,
    held: &Redactions,
) -> AccountUsage {
    let reading = cache.cached(&account.name, now);
    let state = state_of(account, reading.as_ref());
    let retry_at = reading.as_ref().and_then(|s| match s.error {
        Some(PlanUsageError::Throttled { retry_at }) => retry_at,
        _ => None,
    });
    let limits = limits(reading, account.off, held);
    let reason = account
        .unavailable
        .as_deref()
        .filter(|_| state == State::Unavailable);
    AccountUsage {
        name: shown_name(&account.name, held),
        yours: account.yours,
        state,
        limited: limits.limited,
        retry_at,
        reason: reason.map(|reason| masked(reason, held)),
        retry: reason.is_some_and(rereadable),
        windows: if matches!(state, State::Ok | State::Stale) {
            limits.windows
        } else {
            Vec::new()
        },
    }
}
