use std::time::Duration;

use wisp_protocol::plan_usage::{PlanUsageError, UsageAction, UsageState};
use wisp_protocol::settings::names;
use wisp_protocol::{AgentEvent, Billing, ClientCommand};
use wisp_render::chrome::account::{AccountState, billing_word};
use wisp_render::chrome::{Credential, EndpointFacts};
use wisp_render::markdown::Layout;

use super::Presenter;

fn empty() -> UsageState {
    UsageState {
        snapshot: None,
        loading: false,
        stale: false,
        error: None,
    }
}

fn billing(endpoint: &EndpointFacts) -> Billing {
    endpoint
        .credential
        .map_or(Billing::Metered, Credential::billing)
}

impl Presenter {
    pub(super) fn subscribe_usage(&mut self, at: Duration) {
        let endpoint = self.tracker.session().endpoint.clone();
        if self.usage_endpoint.as_ref() == Some(&endpoint) {
            return;
        }
        if let Some(previous) = self.usage_endpoint.take() {
            self.release_usage(previous, at);
        }
        if !self
            .usage_endpoints()
            .iter()
            .any(|facts| facts.name == endpoint && self.usage_eligible(facts))
        {
            return;
        }
        let request = self.next_request();
        if self.command(
            ClientCommand::PlanUsage {
                request,
                endpoint: endpoint.clone(),
                action: UsageAction::Subscribe,
            },
            at,
        ) {
            self.usage_initial = Some(request);
            self.usage_endpoint = Some(endpoint);
        }
    }

    fn release_usage(&mut self, endpoint: String, at: Duration) {
        let request = self.next_request();
        self.command(
            ClientCommand::PlanUsage {
                request,
                endpoint,
                action: UsageAction::Release,
            },
            at,
        );
    }

    pub(super) fn usage_endpoints(&self) -> Vec<EndpointFacts> {
        let mut endpoints = self.facts.endpoints.clone();
        let active = &self.tracker.session().endpoint;
        if !self.usage_catalog
            && !active.is_empty()
            && !endpoints.iter().any(|endpoint| endpoint.name == *active)
        {
            endpoints.push(EndpointFacts {
                models: Vec::new(),
                mark: None,
                name: active.clone(),
                provider: self.facts.provider.clone(),
                credential: self.facts.credential,
                reach: Some(self.facts.endpoint),
                host: self.facts.host.clone(),
                unavailable: None,
                priced: true,
                expired: false,
                key_var: None,
                complete: false,
                default_model: None,
            });
        }
        endpoints.sort_by_key(|endpoint| {
            (
                endpoint.name != *active,
                billing(endpoint) == Billing::Metered,
            )
        });
        endpoints
    }

    fn usage_disabled(&self, endpoint: &EndpointFacts) -> bool {
        endpoint.credential == Some(Credential::AntigravityApp)
            || (endpoint.credential == Some(Credential::AnthropicPlan) && !self.claude_usage)
    }

    fn usage_eligible(&self, endpoint: &EndpointFacts) -> bool {
        billing(endpoint) != Billing::Metered
            && !self.usage_disabled(endpoint)
            && endpoint.unavailable.is_none()
            && !endpoint.expired
            && !self.plan_usage.get(&endpoint.name).is_some_and(|state| {
                matches!(
                    state.error,
                    Some(PlanUsageError::AuthenticationRequired | PlanUsageError::Disabled)
                )
            })
    }

    pub(super) fn invalidate_usage_alias(&mut self, alias: &str, at: Duration) {
        let interested = self.usage_endpoint.as_deref() == Some(alias);
        self.plan_usage.remove(alias);
        if self.usage_endpoint.as_deref() == Some(alias) {
            self.usage_endpoint = None;
            self.usage_initial = None;
        }
        let asked_again = self
            .usage_endpoints()
            .iter()
            .any(|endpoint| endpoint.name == alias && self.usage_eligible(endpoint));
        if interested && !asked_again {
            self.release_usage(alias.to_owned(), at);
        }
    }

    pub(super) fn usage_catalog_event(&mut self, previous: Vec<EndpointFacts>, at: Duration) {
        self.usage_catalog = true;
        let next = self.facts.endpoints.clone();
        let changed: Vec<_> = previous
            .iter()
            .filter(|old| !next.contains(old))
            .map(|old| old.name.clone())
            .collect();
        for alias in changed {
            self.invalidate_usage_alias(&alias, at);
        }
    }

    pub(super) fn usage_setting(&mut self, enabled: bool) {
        self.claude_usage = enabled;
        for endpoint in self
            .usage_endpoints()
            .into_iter()
            .filter(|e| e.credential == Some(Credential::AnthropicPlan))
        {
            if enabled {
                self.plan_usage.remove(&endpoint.name);
            } else {
                self.plan_usage.insert(
                    endpoint.name,
                    UsageState {
                        error: Some(PlanUsageError::Disabled),
                        ..empty()
                    },
                );
            }
        }
    }

    pub(super) fn usage_event(&mut self, event: &AgentEvent, at: Duration) {
        if let AgentEvent::SettingsChanged { changes, .. } = event {
            for change in changes {
                if change.target.spec().name == names::CLAUDE_USAGE
                    && let Some(wisp_protocol::settings::SettingValue::Bool(enabled)) = change.value
                {
                    self.usage_setting(enabled);
                }
            }
        }
        match event {
            AgentEvent::PlanUsageChanged {
                request,
                endpoint,
                state,
            } => {
                let active = self.usage_endpoint.as_ref() == Some(endpoint);
                if !active || (request.is_some() && *request != self.usage_initial) {
                    return;
                }
                if !state.loading && *request == self.usage_initial {
                    self.usage_initial = None;
                }
                let shown = if !self.claude_usage
                    && self.usage_endpoints().iter().any(|facts| {
                        facts.name == *endpoint
                            && facts.credential == Some(Credential::AnthropicPlan)
                    }) {
                    UsageState {
                        error: Some(PlanUsageError::Disabled),
                        ..empty()
                    }
                } else {
                    state.clone()
                };
                self.plan_usage.insert(endpoint.clone(), shown);
            }
            AgentEvent::PlanUsageWarning {
                endpoint, window, ..
            } => {
                let now = (self.now)().as_second();
                let rows = wisp_render::plan_usage::warning_rows(
                    endpoint,
                    window,
                    Layout::new(usize::from(self.size.width), self.glyphs),
                    |at| super::super::reset_time::view(&self.zone, now, at),
                );
                let text = rows
                    .iter()
                    .map(|row| {
                        row.spans
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.transcript.ephemeral_notice(&text);
            }
            _ => {}
        }
        self.subscribe_usage(at);
        self.usage_status();
    }

    pub(super) fn usage_status(&mut self) {
        let candidates = self
            .plan_usage
            .get(&self.tracker.session().endpoint)
            .map(|state| {
                if state.error == Some(PlanUsageError::AuthenticationRequired)
                    && let Some(endpoint) = self
                        .usage_endpoints()
                        .into_iter()
                        .find(|endpoint| endpoint.name == self.tracker.session().endpoint)
                {
                    let hint = crate::app::subscription_login::login_hint(
                        &wisp_render::chrome::one_line(&endpoint.name),
                    );
                    let sep = wisp_render::theme::glyphs::Glyphs::of(self.glyphs).separator;
                    let expired = billing_word(AccountState::Expired);
                    return vec![wisp_render::plan_usage::UsageCandidate {
                        line: wisp_render::styled::StyledLine::new(vec![
                            wisp_render::styled::StyledSpan::new(
                                format!("{expired} {sep} {hint}"),
                                wisp_render::theme::Token::TextMuted,
                            ),
                        ]),
                        measured: false,
                        warns: false,
                    }];
                }
                wisp_render::plan_usage::mini_candidates(
                    state,
                    &self.tracker.session().model,
                    self.facts
                        .endpoint_facts(&self.tracker.session().endpoint)
                        .map(|endpoint| endpoint.provider.as_str()),
                    (self.now)().as_second(),
                    Layout::new(usize::from(self.size.width), self.glyphs),
                )
            })
            .unwrap_or_default();
        if self.status.usage_candidates(candidates) {
            self.frames.mark();
        }
    }
}
