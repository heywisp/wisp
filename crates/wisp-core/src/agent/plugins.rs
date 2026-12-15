use std::sync::Arc;

use wisp_plugin_api::host::{Facts, Fill, Todo};
use wisp_plugin_api::pricing::SpendTotals;
use wisp_protocol::AgentEvent;
use wisp_tool_text::{DATA_BLOCK, NO_USER};

use super::Agent;
use crate::plugin::{KernelHost, PLATFORM, Prices, Snapshot, convert};
use crate::pricing;

impl Agent {
    pub(super) fn plugin_snapshot(&self, host: &KernelHost) -> Snapshot {
        self.snapshot_with(host, self.context_changed())
    }

    pub(super) fn quiet_snapshot(&self, host: &KernelHost) -> Snapshot {
        self.snapshot_with(host, self.context_figures())
    }

    fn snapshot_with(&self, host: &KernelHost, context: AgentEvent) -> Snapshot {
        let applied = self.hooks.applied.as_ref();
        let settings = host
            .owned_settings()
            .into_iter()
            .filter_map(|key| {
                let value = match applied.and_then(|a| a.settings.get(&key)) {
                    Some(value) => value.clone(),
                    None => self.owned_value(&key),
                }?;
                Some((key, value))
            })
            .collect();
        Snapshot {
            facts: Facts {
                model: self.session.model.clone(),
                endpoint_kind: self.provider().kind().as_str().to_owned(),
                effort: self.session.effort.as_str().to_owned(),
                platform: PLATFORM.to_owned(),
                capabilities: self.plugin_capabilities(),
            },
            media_types: self
                .carried_media()
                .iter()
                .map(|t| (*t).to_owned())
                .collect(),
            media_slices: self.carried_slices().to_vec(),
            image_edge: self
                .provider()
                .capabilities(&self.session.model)
                .and_then(|caps| caps.images)
                .map(|images| images.many_image_edge),
            count: self.media_count(),
            clock: self.clock.clone(),
            settings,
            fill: self.plugin_fill(context),
            prices: self.plugin_prices(),
            gate: self.gate.clone(),
            environment: self.environment_facts(),
            terminal: self.terminal.map(crate::jobs::screen::api_size),
            todos: self.snapshot_todos(),
            prompts: self.open_prompts(),
            usage_accounts: self
                .account_basics()
                .into_iter()
                .map(|(summary, yours, usage)| {
                    let subscription = crate::agents::endpoints::summary_inputs(&summary)
                        .is_some_and(|(_, billing, _)| !billing.is_metered());
                    let usage = usage.or_else(|| {
                        subscription.then(|| crate::plugin::host::UsageAccount {
                            name: summary.name.clone(),
                            yours,
                            off: true,
                            expired: false,
                            unavailable: false,
                        })
                    });
                    crate::plugin::host::AccountBasis {
                        name: summary.name,
                        yours,
                        priced: summary.priced,
                        usage,
                    }
                })
                .collect(),
            usage_cache: self.plan_usage.clone(),
            root_spend: (!self.is_child()).then(|| (self.own_spend(), self.accounts.clone())),
            spend_inputs: self.spend_inputs(),
            no_rename: self.no_rename(),
        }
    }

    fn snapshot_todos(&self) -> Arc<[Todo]> {
        if !self.has_todos() {
            return Arc::from([]);
        }
        self.todos
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let origin = self.todos_provenance.get(i).copied().unwrap_or_default();
                let mut item = convert::todo_to_api(item);
                if !origin.text {
                    item.text = crate::session::REDACTED.to_owned();
                }
                if item.section.is_some() && !origin.section {
                    item.section = Some(crate::session::REDACTED.to_owned());
                }
                item
            })
            .collect()
    }

    fn plugin_capabilities(&self) -> Vec<String> {
        let mut capabilities = self.toolbox.capabilities();
        if self.models.turn_form(&self.session.model).is_some() {
            capabilities.push(DATA_BLOCK.to_owned());
        }
        if !self.call_has_user_channel() {
            capabilities.push(NO_USER.to_owned());
        }
        capabilities
    }

    pub(super) fn terminal_shown(&mut self, size: wisp_protocol::TermSize) {
        if !self.is_child() && size.cols > 0 && size.rows > 0 {
            self.terminal = Some(size);
        }
    }

    fn plugin_prices(&self) -> Prices {
        let priced = self.priced();
        let turn = self
            .open_track()
            .and_then(|track| Some((track.usd?, track.lower_bound)));
        let any_priced = self.session_usd > 0.0 || !self.session_lower_bound;
        let session = any_priced.then_some((self.session_usd, self.session_lower_bound));
        let (turn, session) = if priced {
            (turn, session)
        } else {
            (None, None)
        };
        Prices {
            model: self
                .rates(self.endpoint, &self.session.model)
                .filter(|_| priced),
            spend: SpendTotals {
                turn: turn.map(|(usd, _)| pricing::micros(usd)),
                turn_at_least: turn.is_some_and(|(_, at_least)| at_least),
                session: session.map(|(usd, _)| pricing::micros(usd)),
                session_at_least: session.is_some_and(|(_, at_least)| at_least),
            },
        }
    }

    fn plugin_fill(&self, context: AgentEvent) -> Fill {
        let AgentEvent::ContextChanged {
            used,
            used_estimated,
            next,
            window,
            compact_at,
            epoch,
            ..
        } = context
        else {
            return Snapshot::default().fill;
        };
        let figures = self.meter_figures();
        let measured = (!used_estimated).then_some(used);
        Fill {
            estimate: next,
            measured,
            window,
            point: compact_at,
            ceiling: figures.ceiling,
            auto_compact: figures.auto_compact,
            epoch,
            parts: convert::fill_parts(self.parts(measured.unwrap_or(next))),
            cached: self.cached(),
        }
    }
}
