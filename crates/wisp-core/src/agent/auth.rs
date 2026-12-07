use std::sync::Arc;

use tokio::sync::mpsc;
use wisp_protocol::subscription_auth::{
    AuthCommand, AuthEvent, AuthFailureKind, AuthOutcome, Followed, PresetGone, Stayed, Way,
    WayOrigin,
};
use wisp_protocol::{AgentEvent, RejectKind, RequestId};

use super::Agent;
use super::leave::{Leave, LeaveAction, Left, MoveTo, Parked, ParkedLoss, admitted};
use crate::agents::OnAccount;
use crate::agents::endpoints::kind_of;
use crate::endpoints::EndpointName;
use crate::endpoints::goes::{
    Account, Goes, Leaving, answering_on, chat_goes, gone_words, signed_out_elsewhere,
    starts_charging, working_on,
};
use crate::endpoints::host::EndpointHost;

impl Agent {
    pub(super) async fn auth_command(
        &mut self,
        command: AuthCommand,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if let AuthCommand::PreviewLogout { request, names } = command {
            return self.preview_logout(request, names, events).await;
        }
        self.sync_catalog(events).await;
        if self.signing_out.is_some() && matches!(command, AuthCommand::Logout { gone: false, .. })
        {
            return self
                .auth_refused(
                    command.request(),
                    AuthFailureKind::Busy,
                    SIGN_OUT_IN_PROGRESS.to_owned(),
                    events,
                )
                .await;
        }
        let Some(host) = self.queue.endpoints.clone() else {
            self.auth_refused(
                command.request(),
                AuthFailureKind::Unavailable,
                "subscription authentication is unavailable in this session".to_owned(),
                events,
            )
            .await;
            return;
        };
        if matches!(command, AuthCommand::Logout { .. }) {
            return self.logout(host, command, events).await;
        }
        if let Some((_, true)) = host.auth_alias(&command)
            && !self.busy()
            && let Err(message) = self.apply_pending_binding()
        {
            self.auth_refused(command.request(), AuthFailureKind::Busy, message, events)
                .await;
            return;
        }
        self.queue.auth(host, command);
    }

    async fn auth_refused(
        &mut self,
        request: RequestId,
        kind: AuthFailureKind,
        message: String,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let outcome = AuthOutcome::Failed {
            kind,
            message,
            problem: None,
            same_account: None,
        };
        self.auth_answer(request, outcome, events).await;
    }

    async fn auth_answer(
        &mut self,
        request: RequestId,
        outcome: AuthOutcome,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        super::emit(
            events,
            AgentEvent::SubscriptionAuth {
                event: AuthEvent { request, outcome },
            },
        )
        .await;
    }

    pub(super) async fn sync_catalog(&mut self, events: &mpsc::Sender<AgentEvent>) {
        self.place_providers(events).await;
        let Some(catalog) = self.endpoint_catalog.clone() else {
            return;
        };
        catalog.check().await;
        if catalog.revision() != self.catalog_revision {
            self.sync_view(&catalog, events).await;
        }
        let root = self.path().is_root();
        if root {
            self.gone_again(true, events).await;
        }
        if root && !self.busy() {
            let names = catalog.take_removed();
            if !names.is_empty() {
                self.took_elsewhere(names, events).await;
            }
        }
    }

    async fn sync_view(
        &mut self,
        catalog: &crate::endpoints::catalog::CatalogReader,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let revision = catalog.revision();
        let view = catalog.view();
        for entry in &self.unavailable {
            if let Some(provider) = entry.provider
                && !view.lists(&entry.name)
            {
                self.agents
                    .forget_endpoint(&entry.name, None, Some(provider));
            }
        }
        let names: std::collections::BTreeSet<_> = view
            .ready
            .iter()
            .map(|connection| connection.name.clone())
            .collect();
        let active = self.endpoint_name().to_owned();
        if self.leave_account.is_none()
            && self.connected
            && self.child_resume.destination().is_none()
        {
            self.leave_account = Some(crate::agents::endpoints::ExactAccount::connected(
                self.connection(),
            ));
        }
        if !view.ready.iter().any(|connection| {
            connection.name == active && self.check_resumed_connection(connection).is_ok()
        }) && self.child_resume.detach()
        {
            self.endpoint_binding = None;
            self.pause_keep_warm(events).await;
            self.publish_entry(Some(self.pending_displacement()));
        }
        let mut faulted = false;
        for connection in &self.connections {
            if !names.contains(&connection.name) {
                let reason = view
                    .unavailable
                    .iter()
                    .find(|entry| entry.name == connection.name)
                    .map(|entry| entry.reason.as_str());
                let name = EndpointName::parse(&connection.name).unwrap_or_else(EndpointName::env);
                let stays = if connection.name == active {
                    self.stays_words(&connection.name)
                } else {
                    None
                };
                let stayed = stays.is_some();
                let words = stays.unwrap_or_else(|| {
                    reason.map_or_else(
                        || gone_words(&connection.name),
                        |reason| crate::endpoints::unavailable_words(&name, reason),
                    )
                });
                if connection.name == active
                    && (self.binding_fault.is_none() || reason.is_some() || stayed)
                    && self.next_endpoint() == self.endpoint
                {
                    faulted = reason.is_some() && self.binding_fault.is_none();
                    self.binding_fault = Some(match reason {
                        Some(_) if !stayed && self.path().is_root() => format!(
                            "{}; reload it or choose another account (/account OTHER)",
                            crate::endpoints::unavailable(&name, false)
                        ),
                        Some(reason) if !stayed => format!(
                            "{} {}",
                            crate::endpoints::goes::shown(&connection.name),
                            crate::endpoints::cant_be_used(reason)
                        ),
                        _ => words.clone(),
                    });
                }
                self.plan_usage.invalidate(&connection.name);
                self.gone.retain(|(name, _)| name != &connection.name);
                self.gone.push((connection.name.clone(), words));
            }
        }
        let mut active_replaced = false;
        let mut rejected = None;
        for mut connection in view.ready {
            if let Some(index) = self
                .connections
                .iter()
                .position(|old| old.name == connection.name)
            {
                connection.priced = self.connections[index].priced;
                let replaced =
                    !Arc::ptr_eq(&self.connections[index].provider, &connection.provider);
                if replaced {
                    let generation = self
                        .plan_usage
                        .rebind(&connection.name, connection.provider.clone());
                    self.usage_generations
                        .insert(connection.name.clone(), generation);
                }
                let incompatible = self
                    .check_resumed_connection(&connection)
                    .and_then(|()| {
                        self.pending_account_for(index)
                            .map_or(Ok(()), |a| a.check(Some(&connection)))
                    })
                    .err();
                self.connections[index] = connection.clone();
                let retry_problem = self
                    .queue
                    .retry
                    .as_ref()
                    .filter(|retry| retry.endpoint() == index)
                    .and_then(|retry| {
                        incompatible
                            .clone()
                            .or_else(|| retry.continuation.account.check(Some(&connection)).err())
                    });
                if let Some(reason) = retry_problem
                    && let Some(retry) = self.queue.retry.take()
                {
                    self.refuse_retry(retry.request(), reason, events).await;
                }
                if let Some(reason) = incompatible {
                    if index == self.endpoint {
                        faulted = replaced;
                        self.pause_keep_warm(events).await;
                        self.endpoint_binding = None;
                        self.binding_fault = Some(reason);
                        self.binding_detached = true;
                        if replaced && index == self.next_endpoint() {
                            self.drop_compacts(events).await;
                        }
                    } else if index == self.next_endpoint() {
                        if self.resumed_selection_is(index) && !self.child_resume.unbound() {
                            self.set_pending(None);
                        } else if replaced {
                            self.drop_compacts(events).await;
                        }
                        self.pending_endpoint_binding = None;
                        if replaced {
                            rejected = Some(reason);
                        }
                    }
                } else if replaced && index == self.endpoint {
                    active_replaced = !self.child_resume.unbound();
                    self.pause_keep_warm(events).await;
                    self.binding_fault = self.refresh_binding().err();
                    if self.binding_fault.is_none() {
                        self.binding_detached = false;
                    }
                    faulted = self.binding_fault.is_some();
                }
            } else {
                let generation = self
                    .plan_usage
                    .rebind(&connection.name, connection.provider.clone());
                self.usage_generations
                    .insert(connection.name.clone(), generation);
                self.connections.push(connection.clone());
            }
            self.gone.retain(|(name, _)| name != &connection.name);
            self.agents.restore_endpoint(&connection.name);
            if connection.name == active && !self.gone_auto_failed && !self.binding_detached {
                self.gone_elsewhere = None;
            }
        }
        self.unavailable = view.unavailable;
        self.settings.layers.endpoints = view.endpoints.clone();
        self.configure_plan_usage();
        if self.plan_usage.held(&self.session_id) {
            self.refresh_all_plan_usage(false);
        }
        if let Some(host) = &self.hooks.host {
            host.publish(self.quiet_snapshot(host));
            self.plan_usage.wake();
        }
        self.register_held();
        self.catalog_revision = revision;
        self.publish_entry(Some(self.pending_displacement()));
        if let Some(reason) = rejected.or_else(|| self.binding_fault.clone().filter(|_| faulted)) {
            super::emit(events, AgentEvent::rejected(reason)).await;
        }
        if active_replaced {
            self.inbox.clear_returned();
            self.connection_replaced(events).await;
        }
        super::emit(
            events,
            AgentEvent::EndpointsChanged {
                endpoints: view.endpoints,
            },
        )
        .await;
    }
}

pub(super) struct SigningOut {
    request: RequestId,
    to: Option<String>,
    moved: Vec<Followed>,
    stay: Vec<Stayed>,
    losses: Vec<ParkedLoss>,
    pub(super) root_loss: Option<Parked>,
}

#[derive(Default)]
pub(super) struct Departed {
    pub(super) moved: Vec<Followed>,
    stay: Vec<Stayed>,
    pub(super) problem: Option<String>,
    losses: Vec<ParkedLoss>,
    root_loss: Option<Parked>,
}

#[derive(Clone, Copy)]
pub(super) enum DepartureKind {
    Logout,
    Elsewhere,
    Switch,
}

pub(super) struct Departure {
    leaving: Option<String>,
    agents: Vec<OnAccount>,
    dest: Option<String>,
    pub(super) ways: Vec<Way>,
    origin: Option<WayOrigin>,
}

impl Departure {
    pub(super) fn asks(&self) -> bool {
        self.dest.is_none() || !self.ways.is_empty()
    }
}

fn working_on_each(names: &[String], agents: &[&OnAccount]) -> Option<String> {
    let lines: Vec<String> = names
        .iter()
        .filter_map(|name| {
            let on: Vec<String> = agents
                .iter()
                .filter(|a| a.bound.as_deref() == Some(name) || a.effective.account == *name)
                .map(|a| a.agent.clone())
                .collect();
            (!on.is_empty()).then(|| working_on(&on, name))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join(" "))
}

impl Agent {
    pub(super) fn billing_of(&self, name: &str) -> Option<wisp_protocol::Billing> {
        let connection = self.connections.iter().find(|c| c.name == name);
        connection.map(|c| c.provider.billing())
    }

    pub(super) fn forget_known(&self, name: &str) {
        let billing = self.billing_of(name);
        let provider = kind_of(&self.connections, &self.unavailable, name);
        self.agents.forget_endpoint(name, billing, provider);
    }

    fn presets_gone(&self, names: &[String], chat: &[String]) -> Vec<PresetGone> {
        let (presets, places) = self.agents.presets_on(names);
        let places: Vec<_> = places
            .iter()
            .chain(chat)
            .map(|a| self.billing_of(a))
            .collect();
        let presets = presets.into_iter().map(|(preset, account)| {
            let from = self.billing_of(&account);
            let runs = places
                .iter()
                .all(|to| to.is_some_and(|to| !starts_charging(from, to)));
            PresetGone {
                preset,
                account,
                runs,
            }
        });
        presets.collect()
    }

    pub(super) fn way_to<'a>(
        to: &super::Connection,
        origin: Option<&WayOrigin>,
        agents: impl Iterator<Item = &'a OnAccount>,
    ) -> Way {
        let mut way = Way {
            chat: Some(to.name.clone()),
            ..Way::default()
        };
        if let Some(origin) = origin {
            way.origins.insert("/".to_owned(), origin.clone());
        }
        for agent in agents {
            way.follow.push(agent.agent.clone());
            way.origins
                .insert(agent.agent.clone(), agent.effective.clone());
        }
        way.charges = way
            .origins
            .values()
            .any(|origin| starts_charging(origin.billing, to.provider.billing()));
        way
    }

    pub(super) fn departure(&self, names: &[String], chat: Option<&str>) -> Departure {
        let current = self.endpoint_name();
        let origin = self.way_origin(&self.next_pair());
        let root_moves = names.contains(&origin.account);
        let leaving = names
            .iter()
            .find(|n| n.as_str() == current || **n == origin.account)
            .cloned();
        let connections = self.live_destinations();
        let usable: Vec<_> = connections
            .iter()
            .filter(|c| !names.contains(&c.name))
            .collect();
        let left: Vec<_> = usable
            .iter()
            .map(|c| Account {
                name: &c.name,
                provider: c.provider.kind(),
                billing: c.provider.billing(),
            })
            .collect();
        let agents = self.agents.on_accounts(names);
        let mut plan = Departure {
            leaving,
            agents,
            dest: left
                .iter()
                .any(|c| c.name == origin.account)
                .then(|| origin.account.clone()),
            ways: Vec::new(),
            origin: root_moves.then_some(origin),
        };
        if let Some(origin) = &plan.origin {
            let start = self
                .settings
                .layers
                .endpoints
                .iter()
                .find(|e| e.default)
                .map(|e| e.name.as_str());
            let parsed = origin
                .provider
                .as_deref()
                .and_then(crate::endpoints::ProviderKind::parse);
            let from = Leaving {
                name: &origin.account,
                provider: crate::endpoints::goes::leaving_side(self.chat_external(), parsed),
                billing: origin.billing,
            };
            match chat_goes(&left, &from, start) {
                Goes::Continue(to)
                    if left.iter().any(|a| a.name == to && !a.billing.is_metered()) =>
                {
                    plan.dest = Some(to.to_owned())
                }
                goes => {
                    let list = match goes {
                        Goes::Ask(list) => list,
                        Goes::Continue(to) => vec![to],
                    };
                    plan.dest = chat.filter(|c| list.contains(c)).map(str::to_owned);
                    plan.ways = list
                        .iter()
                        .filter_map(|to| {
                            let dest = usable.iter().find(|c| c.name == *to)?;
                            Some(Self::way_to(
                                dest,
                                Some(origin),
                                plan.agents
                                    .iter()
                                    .filter(|a| names.contains(&a.effective.account)),
                            ))
                        })
                        .collect();
                }
            }
        }
        plan
    }

    pub(super) async fn followers(
        names: &[String],
        agents: Vec<OnAccount>,
        to: Option<&MoveTo>,
        selected: Option<&[String]>,
        kind: DepartureKind,
    ) -> Departed {
        let mut asked = Vec::new();
        let elsewhere = matches!(kind, DepartureKind::Elsewhere);
        let switching = matches!(kind, DepartureKind::Switch);
        let retiring: Arc<[String]> = Arc::from(names);
        let mut result = Departed::default();
        for agent in agents {
            #[cfg(test)]
            super::pause(
                &wisp_protocol::AgentPath::new(format!("/{}", agent.agent)),
                "before-leave",
            )
            .await;
            let effective = &agent.effective;
            let (action, gone, moves, charges) = if !names.contains(&effective.account) {
                let Some(bound) = agent
                    .bound
                    .as_ref()
                    .filter(|n| names.contains(n) && !switching)
                else {
                    continue;
                };
                (LeaveAction::Release, bound.clone(), false, false)
            } else {
                let charges = to.is_some_and(|to| starts_charging(effective.billing, to.billing));
                let takes = to.filter(|to| {
                    let named = selected.is_some_and(|paths| paths.contains(&agent.agent));
                    (selected.is_none() || named)
                        && Way::follows(
                            effective.provider.as_deref(),
                            Some(to.provider.as_str()),
                            named,
                            to.billing.is_metered(),
                        )
                        && (!to.billing.is_metered() || to.accept_api)
                });
                let Some(action) = takes
                    .map(|to| LeaveAction::Move(to.clone()))
                    .or_else(|| (!switching).then_some(LeaveAction::Lose { charges }))
                else {
                    continue;
                };
                (
                    action,
                    effective.account.clone(),
                    takes.is_some(),
                    charges && takes.is_none(),
                )
            };
            let (start, answer) = tokio::sync::oneshot::channel();
            let leave = Leave {
                action,
                gone,
                source: agent.effective.account.clone(),
                names: Arc::clone(&retiring),
                elsewhere,
                start,
            };
            if agent
                .leave
                .as_ref()
                .is_some_and(|tx| tx.send(leave).is_ok())
            {
                asked.push((agent, moves, charges, answer));
            }
        }
        let answers = futures::future::join_all(asked.into_iter().map(
            |(agent, moves, charges, answer)| async move {
                let left = admitted(answer, agent.working).await;
                (agent, moves, charges, left)
            },
        ))
        .await;
        let mut blocked = Vec::new();
        for (agent, moves, would_charge, left) in answers {
            let stay = |busy, charges| Stayed {
                agent: agent.agent.clone(),
                charges,
                busy,
                account: agent.effective.account.clone(),
                ..Stayed::default()
            };
            match left {
                Left::Moved(followed) => result.moved.push(followed),
                Left::Released => {}
                Left::Parked(loss, charges) => {
                    if let Some(charges) = charges {
                        result.stay.push(stay(false, charges));
                    }
                    result.losses.push(loss);
                }
                Left::Stayed { charges } => result.stay.push(stay(false, charges)),
                Left::Refused { charges, .. } if elsewhere => {
                    result.stay.push(stay(false, charges))
                }
                Left::Busy if elsewhere => result.stay.push(stay(moves, would_charge)),
                Left::Busy => blocked.push(agent),
                Left::Unconfirmed => {
                    result
                        .problem
                        .get_or_insert_with(|| format!("{}'s move wasn't confirmed", agent.agent));
                }
                Left::Refused { reason, .. } => {
                    result.problem.get_or_insert_with(|| reason.clone());
                }
            }
        }
        if !blocked.is_empty() {
            result.problem = if switching {
                let agents: Vec<_> = blocked.iter().map(|a| a.agent.clone()).collect();
                let provider = blocked
                    .first()
                    .and_then(|a| a.effective.provider.as_deref())
                    .unwrap_or("that provider");
                Some(working_on(&agents, provider))
            } else {
                working_on_each(names, &blocked.iter().collect::<Vec<_>>())
            };
        }
        result
    }

    async fn depart(
        &mut self,
        names: &[String],
        plan: Departure,
        to: Option<&MoveTo>,
        selected: Option<&[String]>,
        kind: DepartureKind,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Departed {
        let mut result = Self::followers(names, plan.agents, to, selected, kind).await;
        if result.problem.is_none()
            && let Some(gone) = &plan.leaving
        {
            if plan.origin.is_none() {
                result.problem = self.apply_pending_binding().err();
                if result.problem.is_none() {
                    self.pause_keep_warm(events).await;
                }
            } else if let Some(to) = to {
                result.problem = self.leave_to(to, events).await.err();
            } else if matches!(kind, DepartureKind::Logout) {
                result.root_loss = Some(self.park_loss(Arc::from(names)));
            } else {
                self.lose_account(gone, events).await;
            }
        }
        result
    }

    fn busy_logout(&self, names: &[String], plan: &Departure) -> Option<(AuthFailureKind, String)> {
        if let Some(name) = &plan.leaving
            && self.busy()
        {
            return Some((
                AuthFailureKind::Busy,
                answering_on(name, "Sign out once it's done, or press esc to stop it."),
            ));
        }
        let working: Vec<_> = plan.agents.iter().filter(|a| a.working).collect();
        working_on_each(names, &working).map(|line| (AuthFailureKind::ChildReference, line))
    }

    fn logout_needs(
        &self,
        names: &[String],
        plan: &Departure,
        deletes_keys_of: Vec<String>,
        new_start: Option<String>,
    ) -> AuthOutcome {
        let fixed = plan.ways.is_empty();
        let mut ways = plan.ways.clone();
        if fixed
            && let Some(to) = plan
                .dest
                .as_deref()
                .and_then(|to| self.live_destination(to))
        {
            let agents = plan
                .agents
                .iter()
                .filter(|a| names.contains(&a.effective.account));
            let way = Self::way_to(&to, plan.origin.as_ref(), agents);
            if !way.origins.is_empty() {
                ways.push(way);
            }
        }
        let chat: Vec<_> = if fixed {
            plan.dest.iter().cloned().collect()
        } else {
            ways.iter().filter_map(|w| w.chat.clone()).collect()
        };
        AuthOutcome::LogoutNeeds {
            fixed,
            deletes_keys_of,
            new_start,
            presets: self.presets_gone(names, &chat),
            ways,
        }
    }

    pub(super) async fn preview_logout(
        &mut self,
        request: RequestId,
        names: Vec<String>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(host) = self.queue.endpoints.clone() else {
            return self
                .auth_answer(request, crate::endpoints::host::unavailable(), events)
                .await;
        };
        if names.is_empty() {
            return self
                .auth_refused(
                    request,
                    AuthFailureKind::StaleRequest,
                    "Sign-out preview requires account names.".to_owned(),
                    events,
                )
                .await;
        }
        let plan = self.departure(&names, None);
        if let Some((kind, line)) = self.busy_logout(&names, &plan) {
            return self.auth_refused(request, kind, line, events).await;
        }
        let destination = plan
            .dest
            .clone()
            .or_else(|| plan.ways.first().and_then(|w| w.chat.clone()));
        let outcome = match host.check_logout(names.clone(), destination, false).await {
            Some(failed @ AuthOutcome::Failed { .. }) => failed,
            Some(AuthOutcome::LogoutNeeds {
                deletes_keys_of,
                new_start,
                ..
            }) => self.logout_needs(&names, &plan, deletes_keys_of, new_start),
            _ => self.logout_needs(&names, &plan, Vec::new(), None),
        };
        self.auth_answer(request, outcome, events).await;
    }

    pub(super) async fn followers_moved(
        request: RequestId,
        to: Option<String>,
        moved: Vec<Followed>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if let Some(to) = to
            && !moved.is_empty()
        {
            super::emit(events, AgentEvent::FollowersMoved { request, to, moved }).await;
        }
    }

    async fn logout(
        &mut self,
        host: Arc<dyn EndpointHost>,
        mut command: AuthCommand,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let AuthCommand::Logout {
            request,
            alias,
            also,
            chat,
            confirmed,
            follow,
            gone,
            accept_api,
        } = command.clone()
        else {
            return;
        };
        let names: Vec<_> = std::iter::once(alias).chain(also).collect();
        if gone {
            return self
                .gone_answer(request, names, chat, follow, accept_api, events)
                .await;
        }
        let plan = self.departure(&names, chat.as_deref());
        let to = plan
            .dest
            .as_deref()
            .and_then(|name| self.live_destination(name))
            .map(|c| MoveTo::new(&c, accept_api));
        let destination = plan
            .dest
            .clone()
            .or_else(|| plan.ways.first().and_then(|w| w.chat.clone()));
        let (keys, new_start) = match host
            .check_logout(names.clone(), destination, confirmed)
            .await
        {
            Some(failed @ AuthOutcome::Failed { .. }) => {
                return self.auth_answer(request, failed, events).await;
            }
            Some(AuthOutcome::LogoutNeeds {
                deletes_keys_of,
                new_start,
                ..
            }) => (Some(deletes_keys_of), new_start),
            _ => (None, None),
        };
        if let Some((kind, line)) = self.busy_logout(&names, &plan) {
            return self.auth_refused(request, kind, line, events).await;
        }
        let needs_fixed = to.as_ref().is_some_and(|to| {
            (plan.origin.is_some() && to.billing.is_metered())
                || plan.agents.iter().any(|a| {
                    names.contains(&a.effective.account)
                        && (to.billing.is_metered()
                            || a.effective.provider.as_deref() != Some(to.provider.as_str()))
                })
        });
        if (!confirmed && (keys.is_some() || !plan.ways.is_empty() || needs_fixed))
            || (chat.is_none() && (!plan.ways.is_empty() || needs_fixed))
        {
            let needs = self.logout_needs(&names, &plan, keys.unwrap_or_default(), new_start);
            return self.auth_answer(request, needs, events).await;
        }
        if chat
            .as_deref()
            .is_some_and(|name| plan.dest.as_deref() != Some(name))
            || !valid_consent(&plan, to.as_ref(), &follow)
        {
            return self
                .auth_refused(
                    request,
                    AuthFailureKind::StaleRequest,
                    CHOICE_CHANGED.to_owned(),
                    events,
                )
                .await;
        }
        if !self.busy()
            && let Err(message) = self.apply_pending_binding()
        {
            return self
                .auth_refused(request, AuthFailureKind::Busy, message, events)
                .await;
        }
        let selected = (confirmed || chat.is_some()).then_some(follow.as_slice());
        let result = self
            .depart(
                &names,
                plan,
                to.as_ref(),
                selected,
                DepartureKind::Logout,
                events,
            )
            .await;
        let name = to.map(|to| to.account);
        if let Some(line) = result.problem {
            ParkedLoss::finish_all(result.losses, &[]).await;
            Self::followers_moved(request, name, result.moved, events).await;
            return self
                .auth_refused(request, AuthFailureKind::ChildReference, line, events)
                .await;
        }
        if let AuthCommand::Logout { chat, .. } = &mut command {
            chat.clone_from(&name);
        }
        self.signing_out = Some(SigningOut {
            request,
            to: name,
            moved: result.moved,
            stay: result.stay,
            losses: result.losses,
            root_loss: result.root_loss,
        });
        self.queue.auth(host, command);
    }

    async fn gone_answer(
        &mut self,
        request: RequestId,
        names: Vec<String>,
        chat: Option<String>,
        follow: Vec<String>,
        accept_api: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let names: Vec<_> = names
            .into_iter()
            .filter(|name| {
                self.gone.iter().any(|(n, _)| n == name)
                    || ((self.gone_auto_failed || self.binding_detached)
                        && self
                            .gone_elsewhere
                            .as_ref()
                            .is_some_and(|gone| gone.contains(name)))
            })
            .collect();
        let plan = self.departure(&names, chat.as_deref());
        let to = plan
            .dest
            .as_deref()
            .and_then(|name| self.live_destination(name))
            .map(|c| MoveTo::new(&c, accept_api));
        if self
            .gone_elsewhere
            .as_ref()
            .is_none_or(|gone| !gone.iter().all(|name| names.contains(name)))
            || chat
                .as_deref()
                .is_some_and(|name| plan.dest.as_deref() != Some(name))
            || (chat.is_none() && !plan.ways.is_empty())
            || !valid_consent(&plan, to.as_ref(), &follow)
        {
            return self
                .auth_refused(
                    request,
                    AuthFailureKind::StaleRequest,
                    CHOICE_CHANGED.to_owned(),
                    events,
                )
                .await;
        }
        let selected = chat.as_ref().map(|_| follow.as_slice());
        let result = self
            .depart(
                &names,
                plan,
                to.as_ref(),
                selected,
                DepartureKind::Elsewhere,
                events,
            )
            .await;
        let recovered = self.gone_auto_failed
            && result.problem.is_none()
            && to.is_some()
            && self.active_binding_ready();
        let outcome = AuthOutcome::LoggedOut {
            alias: names.first().cloned().unwrap_or_default(),
            remote_revoked: false,
            cleanup_pending: false,
            also: names.iter().skip(1).cloned().collect(),
            left_sign_ins: Vec::new(),
            left_keys: Vec::new(),
            new_start: None,
            moved: result.moved,
            stay: result.stay,
            stopped: result.problem,
            presets: Vec::new(),
        };
        self.auth_answer(request, outcome, events).await;
        if recovered {
            self.resume_gone(events).await;
        } else if self.gone_elsewhere.is_none() {
            self.release_gone(events).await;
        }
    }

    pub(super) fn clear_gone_hold(&mut self) {
        self.gone_auto_failed = false;
        self.gone_elsewhere = None;
    }

    pub(super) async fn resume_gone(&mut self, events: &mpsc::Sender<AgentEvent>) {
        self.clear_gone_hold();
        self.release_gone(events).await;
    }

    async fn continue_gone(
        &mut self,
        names: &[String],
        plan: Departure,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Departed {
        let to = plan
            .dest
            .as_deref()
            .and_then(|name| self.live_destination(name))
            .map(|c| MoveTo::new(&c, false));
        self.depart(
            names,
            plan,
            to.as_ref(),
            None,
            DepartureKind::Elsewhere,
            events,
        )
        .await
    }

    async fn release_gone(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let ids = self.inbox.unhold();
        self.gone_released |= !ids.is_empty();
        self.unheld_as(ids, false, events).await;
    }

    async fn report_gone_result(
        &mut self,
        names: Vec<String>,
        result: Departed,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        super::emit(
            events,
            gone_event(names, result.moved, result.stay, Vec::new()),
        )
        .await;
        if let Some(problem) = result.problem {
            super::emit(events, AgentEvent::rejected(&problem)).await;
            return false;
        }
        true
    }

    async fn took_elsewhere(&mut self, mut names: Vec<String>, events: &mpsc::Sender<AgentEvent>) {
        for name in &names {
            self.forget_known(name);
        }
        if self.gone_auto_failed {
            if let Some(unresolved) = &self.gone_elsewhere {
                names.retain(|name| !unresolved.contains(name));
            }
            if !names.is_empty() {
                super::emit(
                    events,
                    gone_event(names, Vec::new(), Vec::new(), Vec::new()),
                )
                .await;
            }
            return;
        }
        let plan = self.departure(&names, None);
        if plan.asks() {
            if let Some(name) = &plan.leaving {
                let stays = self.stays_words(name);
                self.binding_fault = Some(stays.unwrap_or_else(|| signed_out_elsewhere(name)));
            }
            self.gone_elsewhere = Some(names.clone());
            let ways = plan.ways;
            super::emit(events, gone_event(names, Vec::new(), Vec::new(), ways)).await;
            self.gone_again(true, events).await;
            return;
        }
        let leaving = plan.leaving.clone();
        let result = self.continue_gone(&names, plan, events).await;
        if !self.report_gone_result(names.clone(), result, events).await
            && let Some(name) = leaving
        {
            let stays = self.stays_words(&name);
            self.binding_fault = Some(stays.unwrap_or_else(|| signed_out_elsewhere(&name)));
            self.gone_elsewhere = Some(names);
            self.gone_auto_failed = true;
            self.hold_gone(events).await;
        }
    }

    pub(super) async fn gone_again(
        &mut self,
        release: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Option<RejectKind> {
        let names = self
            .gone_elsewhere
            .clone()
            .filter(|_| self.track.is_none())?;
        let next = self.connection_name(self.next_endpoint());
        if !self.gone_auto_failed {
            if !names.iter().any(|name| name == next) {
                self.resume_gone(events).await;
                return None;
            }
            let plan = self.departure(&names, None);
            if !plan.asks() {
                let result = self.continue_gone(&names, plan, events).await;
                if self.report_gone_result(names, result, events).await {
                    if release {
                        self.release_gone(events).await;
                    }
                    return None;
                }
                self.gone_auto_failed = true;
            }
        }
        if release && self.inbox.has_unheld() {
            self.hold_gone(events).await;
        }
        Some(RejectKind::AccountGone)
    }

    pub(super) fn removal_waits(&self) -> bool {
        self.path().is_root()
            && self.busy()
            && self
                .endpoint_catalog
                .as_ref()
                .is_some_and(|catalog| catalog.removing(self.endpoint_name()))
    }

    pub(super) async fn hold_gone(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let held = self.inbox.hold();
        self.held(held, wisp_protocol::WithdrawnBy::TurnFailed, events)
            .await;
        self.refuse_gone(None, events).await;
    }

    pub(super) async fn refuse_gone(
        &mut self,
        id: Option<wisp_protocol::InputId>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(names) = self.gone_elsewhere.clone() else {
            return;
        };
        let ways = self.departure(&names, None).ways;
        super::emit(events, gone_event(names, Vec::new(), Vec::new(), ways)).await;
        let reason = self
            .binding_fault
            .clone()
            .unwrap_or_else(|| CHOICE_CHANGED.to_owned());
        self.refuse(id, RejectKind::AccountGone, reason, events)
            .await;
    }

    pub(super) async fn signed_out(
        &mut self,
        event: &mut AuthEvent,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(out) = self.signing_out.take_if(|out| out.request == event.request) else {
            return;
        };
        let names: Vec<String> = match &event.outcome {
            AuthOutcome::LoggedOut { alias, also, .. } => {
                std::iter::once(alias).chain(also).cloned().collect()
            }
            _ => Vec::new(),
        };
        ParkedLoss::finish_all(out.losses, &names).await;
        if let Some(loss) = out.root_loss {
            self.finish_parked_loss(loss, &names, None, events).await;
        }
        if let AuthOutcome::LoggedOut {
            moved,
            stay,
            presets,
            ..
        } = &mut event.outcome
        {
            *moved = out.moved;
            *stay = out
                .stay
                .into_iter()
                .filter(|a| names.contains(&a.account))
                .collect();
            *presets = self.presets_gone(&names, &[self.endpoint_name().to_owned()]);
            for name in &names {
                self.forget_known(name);
            }
        } else {
            Self::followers_moved(event.request, out.to, out.moved, events).await;
        }
    }
}

pub(super) const SIGN_OUT_IN_PROGRESS: &str = "Sign-out is already in progress.";

pub(super) const CHOICE_CHANGED: &str = "That account choice has changed. Choose again.";

fn valid_consent(plan: &Departure, to: Option<&MoveTo>, follow: &[String]) -> bool {
    let moving = plan.origin.is_some() || !follow.is_empty();
    !moving || to.is_none_or(|to| to.billing.is_metered() == to.accept_api)
}

fn gone_event(
    names: Vec<String>,
    moved: Vec<Followed>,
    stay: Vec<Stayed>,
    ways: Vec<Way>,
) -> AgentEvent {
    AgentEvent::AccountsGone {
        names,
        moved,
        stay,
        ways,
    }
}

pub(super) async fn catalog_changed(changes: &mut Option<tokio::sync::watch::Receiver<u64>>) {
    if let Some(changes) = changes
        && changes.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Fake, Knobs, Step, assert_tool_output_redacted};
    use crate::endpoints::ProviderKind;
    use crate::endpoints::testing::{AuthHost, CANARY};
    use crate::kit::Connect;
    use crate::models::list::ModelList;
    use wisp_protocol::subscription_auth::SubscriptionProvider;
    use wisp_protocol::{Billing, ClientCommand, DeliveryMode, Effort, InputId, RequestId, Secret};

    fn provider_catalog() -> wisp_protocol::Catalog {
        use wisp_plugin_testkit::hooks as kit;
        crate::plugin::testing::turn_lines(vec![(
            kit::manifest("gemini", ""),
            kit::instantiate(kit::none(), kit::Calls::default()),
        )])
        .catalog
    }

    fn sides(external: bool) -> [(ProviderKind, Billing); 2] {
        let mut pair = [
            (ProviderKind::Anthropic, Billing::AnthropicPlan),
            (ProviderKind::Antigravity, Billing::AntigravityPlan),
        ];
        if external {
            pair.reverse();
        }
        pair
    }

    fn fake_on(
        name: &str,
        kind: ProviderKind,
        billing: Billing,
        launch: Option<&std::path::Path>,
    ) -> (crate::agent::Connection, Arc<Fake>) {
        let external = launch
            .filter(|_| kind.external())
            .map(crate::test_guard::external_launch);
        let provider = Fake::with(
            Knobs {
                kind: Some(kind),
                billing: Some(billing),
                external,
                ..Knobs::default()
            },
            [],
        );
        let connection = crate::agent::Connection {
            provider: provider.clone(),
            ..crate::agents::testing::connection(name, None)
        };
        (connection, provider)
    }

    struct OpenedChat {
        agent: Agent,
        host: Arc<AuthHost>,
        events: mpsc::Sender<AgentEvent>,
        received: mpsc::Receiver<AgentEvent>,
    }

    impl OpenedChat {
        async fn sync(&mut self) {
            self.agent.sync_catalog(&self.events).await;
            while self.received.try_recv().is_ok() {}
        }
    }

    fn chat_on(
        source: crate::agent::Connection,
        rest: Vec<crate::agent::Connection>,
        external: bool,
    ) -> OpenedChat {
        let host = AuthHost::with_connections(source, rest);
        let connected = host.catalog.connect("/").unwrap();
        let mut session = crate::agent::default_session();
        if external {
            session.model.clear();
        }
        let agent = Agent::new(connected.provider, session)
            .with_connections(connected.ready, connected.unavailable, "source")
            .with_endpoint_host(host.clone());
        let (events, received) = mpsc::channel(64);
        OpenedChat {
            agent,
            host,
            events,
            received,
        }
    }

    #[tokio::test]
    async fn another_providers_switch_applies_now_and_announces_the_catalog_right_after_its_answer()
    {
        let host = AuthHost::new();
        for (kind, alias) in [
            (ProviderKind::Gemini, "g1"),
            (ProviderKind::Antigravity, "ag1"),
        ] {
            let fake = Fake::with(
                Knobs {
                    kind: Some(kind),
                    ..Knobs::default()
                },
                [],
            );
            *host.next_provider.lock().unwrap() = Some(fake);
            host.load(alias);
        }
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_catalog(provider_catalog())
            .with_endpoint_host(host.clone());
        agent.hooks.pre_turn = true;
        let (events, mut received) = mpsc::channel(128);
        agent
            .idle_command(
                crate::plugin::testing::plugin_switch(
                    100,
                    "gemini",
                    wisp_protocol::settings::ENABLED_KEY,
                    false,
                ),
                &events,
            )
            .await;
        let mut seen = Vec::new();
        while let Ok(event) = received.try_recv() {
            seen.push(event);
        }
        let answer = seen.iter().position(|event| matches!(event, AgentEvent::SettingsChanged { answers: Some(RequestId(100)), changes, .. } if changes[0].when == wisp_protocol::settings::When::Now)).unwrap();
        let AgentEvent::CatalogChanged { catalog } = &seen[answer + 1] else {
            panic!("the catalog follows the answer: {seen:?}");
        };
        assert!(
            !catalog
                .plugins
                .iter()
                .find(|plugin| plugin.id == "gemini")
                .unwrap()
                .enabled
        );
        assert_eq!(host.catalog.providers_off().get("gemini"), Some(&false));
        assert!(
            host.catalog
                .view()
                .unavailable
                .iter()
                .any(|entry| entry.name == "g1" && entry.reason == "gemini is off")
        );
        assert_eq!(
            agent.find_endpoint("g1").unwrap_err(),
            "account \"g1\" is unavailable: gemini is off"
        );
        assert!(
            host.catalog
                .view()
                .ready
                .iter()
                .any(|connection| connection.name == "ag1")
        );
        assert!(
            !host
                .catalog
                .view()
                .unavailable
                .iter()
                .any(|entry| entry.name == "ag1")
        );
        assert!(agent.find_endpoint("ag1").is_ok());
    }

    #[tokio::test]
    async fn a_childs_plugin_switch_never_changes_the_trees_provider_set() {
        let host = AuthHost::new();
        let connected = host.catalog.connect("/worker").unwrap();
        let mut child = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_catalog(provider_catalog())
            .with_path(wisp_protocol::AgentPath::new("/worker"))
            .with_endpoint_catalog(Some(host.catalog.clone()));
        let (events, mut received) = mpsc::channel(128);
        child
            .idle_command(
                crate::plugin::testing::plugin_switch(
                    100,
                    "gemini",
                    wisp_protocol::settings::ENABLED_KEY,
                    false,
                ),
                &events,
            )
            .await;
        child.sync_catalog(&events).await;
        let mut answered = false;
        while let Ok(event) = received.try_recv() {
            if let AgentEvent::SettingsChanged {
                answers: Some(RequestId(100)),
                changes,
                ..
            } = event
            {
                assert_eq!(changes[0].when, wisp_protocol::settings::When::NextTurn);
                answered = true;
            }
        }
        assert!(answered);
        assert!(host.catalog.providers_off().is_empty());
    }

    #[tokio::test]
    async fn queued_root_work_allows_reauthorization_without_becoming_admitted_work() {
        let host = AuthHost::new();
        host.load("plan");
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        agent.inbox.place(super::super::inbox::Input {
            id: InputId("queued".to_owned()),
            mode: DeliveryMode::Queue,
            text: "queued work".to_owned(),
            images: Vec::new(),
            refs: Vec::new(),
            held: true,
            from: None,
            arrival: Some(1),
            note: None,
            checklist_spans: Vec::new(),
            revision_unlogged: false,
        });
        let (events, mut received) = mpsc::channel(64);
        for command in [
            AuthCommand::Start {
                request: RequestId(1),
                provider: SubscriptionProvider::ChatGpt,
                alias: Some("env".to_owned()),
                reauthorize: true,
            },
            AuthCommand::Finish {
                request: RequestId(2),
                login: RequestId(1),
                response: None,
                alias: None,
            },
            crate::endpoints::testing::logout(3, "plan"),
        ] {
            agent.auth_command(command, &events).await;
            let done = agent.queue.done().await;
            agent.finish(done, &events).await;
        }
        assert_eq!(
            *host.calls.lock().unwrap(),
            vec![RequestId(1), RequestId(2), RequestId(3)]
        );
        while let Ok(event) = received.try_recv() {
            assert!(!matches!(
                event,
                AgentEvent::SubscriptionAuth {
                    event: AuthEvent {
                        outcome: AuthOutcome::Failed { .. },
                        ..
                    }
                }
            ));
        }
        assert!(host.catalog.begin_logout("env").is_err());
        assert!(agent.track.is_none());
        assert_eq!(agent.inbox.len(), 1);
    }

    #[tokio::test]
    async fn authentication_challenges_and_secret_replies_never_create_log_records() {
        let host = AuthHost::new();
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_endpoint_host(host);
        let (events, mut received) = mpsc::channel(32);
        agent
            .auth_command(
                AuthCommand::Start {
                    request: RequestId(1),
                    provider: SubscriptionProvider::ChatGpt,
                    alias: Some("plan".to_owned()),
                    reauthorize: false,
                },
                &events,
            )
            .await;
        let done = agent.queue.done().await;
        agent.finish(done, &events).await;
        let challenge = received.recv().await.unwrap();
        assert!(challenge.is_private_auth());
        assert!(super::super::log_record(&challenge, None).is_none());
        assert!(!format!("{challenge:?}").contains(CANARY));
        agent
            .auth_command(
                AuthCommand::Finish {
                    request: RequestId(2),
                    login: RequestId(1),
                    response: Some(Secret::new(CANARY)),
                    alias: None,
                },
                &events,
            )
            .await;
        let done = agent.queue.done().await;
        agent.finish(done, &events).await;
        while let Ok(event) = received.try_recv() {
            assert!(!serde_json::to_string(&event).unwrap().contains(CANARY));
            if matches!(event, AgentEvent::SubscriptionAuth { .. }) {
                assert!(super::super::log_record(&event, None).is_none());
            }
        }
        assert!(agent.history.is_empty());
        assert_eq!(agent.turns, 0);
    }
    #[tokio::test]
    async fn a_configured_root_refuses_an_in_place_api_replacement() {
        let [(kind, billing), _] = sides(false);
        let (source, _) = fake_on("source", kind, billing, None);
        let chat = chat_on(source, Vec::new(), false);
        let (mut agent, host, events) = (chat.agent, chat.host, chat.events);
        let _received = chat.received;
        assert!(agent.leave_account.is_none());
        let api = Fake::new([]);
        *host.next_provider.lock().unwrap() = Some(api.clone());
        host.load("source");
        agent.sync_catalog(&events).await;
        assert!(
            agent
                .binding_problem()
                .unwrap()
                .contains("no longer available as chosen")
        );
        let (_send, mut commands) = mpsc::channel(4);
        assert!(
            agent
                .run_turn(
                    "Do not call the replacement".to_owned(),
                    &mut commands,
                    &events
                )
                .await
                .is_none()
        );
        assert!(api.sent().is_empty());
        agent
            .change_settings(Some("source".to_owned()), None, None, &events)
            .await;
        assert!(agent.binding_problem().is_none());

        let openai = Fake::with(
            Knobs {
                kind: Some(ProviderKind::OpenAi),
                ..Knobs::default()
            },
            [],
        );
        *host.next_provider.lock().unwrap() = Some(openai);
        host.load("source");
        agent.sync_catalog(&events).await;
        assert!(agent.binding_problem().is_some());
        agent
            .change_settings(
                Some("source".to_owned()),
                Some("gpt-6.2-sol".to_owned()),
                None,
                &events,
            )
            .await;
        assert!(agent.binding_problem().is_none());
    }

    #[tokio::test]
    async fn an_in_place_crossing_replacement_keeps_the_chats_original_side() {
        use crate::endpoints::goes::crossing;

        for chat_external in [false, true] {
            let dir = crate::test_guard::ScratchDir::new("wisp-core-", "in-place-crossing");
            let [(start_kind, start_bill), (other_kind, other_bill)] = sides(chat_external);
            let launch = Some(dir.root.as_path());
            let (source, _) = fake_on("source", start_kind, start_bill, launch);
            let (same, same_spare) = fake_on("same-spare", start_kind, start_bill, launch);
            let (other, other_spare) = fake_on("other-spare", other_kind, other_bill, launch);
            let mut chat = chat_on(source, vec![same, other], chat_external);
            let (_, replaced) = fake_on("source", other_kind, other_bill, launch);
            *chat.host.next_provider.lock().unwrap() = Some(replaced.clone());
            chat.host.load("source");
            chat.sync().await;
            let (mut agent, events, mut received) = (chat.agent, chat.events, chat.received);

            assert!(
                agent
                    .binding_problem()
                    .unwrap()
                    .contains("no longer available as chosen")
            );
            assert_eq!(agent.chat_external(), chat_external);

            agent
                .change_settings(Some("source".to_owned()), None, None, &events)
                .await;
            let want_self = crossing(chat_external, other_kind, "source").unwrap();
            let mut reasons = Vec::new();
            while let Ok(event) = received.try_recv() {
                assert!(!matches!(event, AgentEvent::SettingsChanged { .. }));
                if let AgentEvent::Rejected { reason, .. } = event {
                    reasons.push(reason);
                }
            }
            assert_eq!(reasons, [want_self]);
            assert!(agent.binding_problem().is_some());
            assert!(agent.settings.pending.is_none());

            let other_idx = agent.find_endpoint("other-spare").unwrap();
            let same_idx = agent.find_endpoint("same-spare").unwrap();
            assert_eq!(
                agent.move_refused(other_idx),
                crossing(chat_external, other_kind, "other-spare")
            );
            assert_eq!(agent.move_refused(same_idx), None);

            let plan = agent.departure(&["source".to_owned()], None);
            assert_eq!(plan.dest.as_deref(), Some("same-spare"));
            assert!(plan.ways.is_empty());

            agent
                .change_settings(Some("same-spare".to_owned()), None, None, &events)
                .await;
            assert_eq!(agent.next_pair().endpoint, same_idx);
            agent.apply_pending_binding().unwrap();
            assert_eq!(agent.endpoint_name(), "same-spare");
            assert!(agent.binding_problem().is_none());
            assert!(replaced.sent().is_empty());
            assert!(other_spare.sent().is_empty());
            assert!(same_spare.sent().is_empty());
            assert!(!dir.root.join("acp-received.jsonl").exists());
        }
    }

    #[tokio::test]
    async fn active_reauthorization_marks_the_existing_rebuild_boundary_without_editing_history() {
        let host = AuthHost::new();
        host.load("plan");
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        agent
            .history
            .push(wisp_protocol::Message::user_text("kept history"));
        let before = agent.history.clone();
        let (events, mut received) = mpsc::channel(32);
        let installed = |host: &AuthHost| {
            let view = host.catalog.view();
            view.ready
                .into_iter()
                .find(|c| c.name == "env")
                .unwrap()
                .provider
        };
        let bound = |agent: &Agent| {
            let generation = agent.provider().generation().unwrap();
            let binding = agent.endpoint_binding.as_ref();
            binding.is_some_and(|binding| binding.covers(&generation, agent.path().as_str()))
        };
        let model = agent.session.model.clone();
        let entry = crate::models::list::tests::entry(&model, 1, 272_000);
        let list = ModelList::parse(&crate::models::list::tests::wire(&[entry])).unwrap();
        let knobs = Knobs {
            list: Some(Arc::new(list)),
            ..Knobs::default()
        };
        *host.next_provider.lock().unwrap() = Some(Fake::with(knobs, []));
        let window = |agent: &Agent, name: &str| {
            let row = agent.listed_row(name, &model);
            let resolved =
                agent
                    .models
                    .resolve(name, &model, row.as_ref(), agent.session.max_tokens);
            resolved.window.map(|w| w.tokens)
        };
        assert_ne!(window(&agent, "env"), Some(272_000));
        for sign_in in [
            |host: &AuthHost| host.load("env"),
            |host: &AuthHost| host.elsewhere(&[], &["env"]),
        ] {
            let old = agent.provider().clone();
            sign_in(&host);
            agent.sync_catalog(&events).await;
            assert_eq!(agent.history, before);
            assert_eq!(window(&agent, "env"), Some(272_000));
            assert_ne!(window(&agent, "plan"), Some(272_000));
            assert!(old.generation().unwrap().admit().is_err());
            assert!(agent.provider().generation().unwrap().admit().is_ok());
            assert!(Arc::ptr_eq(agent.provider(), &installed(&host)));
            assert!(bound(&agent));
            let mut rebuilt = 0;
            while let Ok(event) = received.try_recv() {
                rebuilt += usize::from(matches!(
                    event,
                    AgentEvent::SettingsChanged {
                        cache: wisp_protocol::CacheEffect::Rebuilt {
                            reason: wisp_protocol::RebuildReason::EndpointSwitch
                        },
                        ..
                    }
                ));
                assert!(!matches!(event, AgentEvent::AccountsGone { .. }));
            }
            assert_eq!(rebuilt, 1);
        }
        host.elsewhere(&["plan"], &[]);
        agent.sync_catalog(&events).await;
        host.elsewhere(&["env"], &[]);
        agent.sync_catalog(&events).await;
        host.elsewhere(&[], &["env"]);
        agent.sync_catalog(&events).await;
        assert!(Arc::ptr_eq(agent.provider(), &installed(&host)));
        assert!(bound(&agent));
    }

    #[tokio::test]
    async fn deleting_and_recreating_an_inactive_alias_clears_the_agents_gone_entry() {
        let host = AuthHost::new();
        host.load("plan");
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        let (events, _received) = mpsc::channel(32);
        agent
            .auth_command(crate::endpoints::testing::logout(1, "plan"), &events)
            .await;
        let done = agent.queue.done().await;
        agent.finish(done, &events).await;
        assert!(agent.find_endpoint("plan").is_err());
        assert!(
            !agent
                .settings
                .layers
                .endpoints
                .iter()
                .any(|endpoint| endpoint.name == "plan")
        );
        host.load("plan");
        agent.sync_catalog(&events).await;
        assert!(agent.find_endpoint("plan").is_ok());
        assert!(!agent.gone.iter().any(|(name, _)| name == "plan"));
    }

    #[tokio::test]
    async fn a_host_signout_failure_reports_acknowledged_children_before_the_error() {
        let mut agent = Agent::new(Fake::new([]), crate::agent::default_session());
        let request = RequestId(7);
        agent.signing_out = Some(SigningOut {
            request,
            to: Some("other".into()),
            moved: vec![Followed {
                agent: "worker".into(),
                model: "model".into(),
                effort: Effort::Low,
                rebuild_usd: Some(0.08),
                from: None,
                to: None,
            }],
            stay: vec![],
            losses: Vec::new(),
            root_loss: None,
        });
        let (events, mut received) = mpsc::channel(32);
        agent
            .finish(
                crate::agent::queue::Done::Auth(AuthEvent {
                    request,
                    outcome: AuthOutcome::Failed {
                        kind: AuthFailureKind::Storage,
                        message: "Storage refused.".into(),
                        problem: None,
                        same_account: None,
                    },
                }),
                &events,
            )
            .await;
        assert!(
            matches!(received.recv().await.unwrap(), AgentEvent::FollowersMoved { request: id, moved, .. } if id == request && moved[0].agent == "worker")
        );
        assert!(matches!(
            received.recv().await.unwrap(),
            AgentEvent::SubscriptionAuth {
                event: AuthEvent {
                    outcome: AuthOutcome::Failed {
                        kind: AuthFailureKind::Storage,
                        ..
                    },
                    ..
                }
            }
        ));
    }

    #[tokio::test]
    async fn a_second_signout_cannot_replace_the_first_response() {
        let host = AuthHost::new();
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        let (events, mut received) = mpsc::channel(32);
        agent
            .auth_command(crate::endpoints::testing::logout(1, "env"), &events)
            .await;
        agent
            .auth_command(crate::endpoints::testing::logout(2, "env"), &events)
            .await;
        assert!(
            std::iter::from_fn(|| received.try_recv().ok()).any(|e| matches!(
                e,
                AgentEvent::SubscriptionAuth {
                    event: AuthEvent {
                        request: RequestId(2),
                        outcome: AuthOutcome::Failed {
                            kind: AuthFailureKind::Busy,
                            message,
                            ..
                        }
                    }
                } if message == SIGN_OUT_IN_PROGRESS
            ))
        );
        assert_eq!(
            agent.check_resume_destination(agent.endpoint).unwrap_err(),
            SIGN_OUT_IN_PROGRESS
        );
        assert_eq!(agent.signing_out.as_ref().unwrap().request, RequestId(1));
        let done = agent.queue.done().await;
        agent.finish(done, &events).await;
        assert_eq!(*host.calls.lock().unwrap(), [RequestId(1)]);
    }

    #[tokio::test]
    async fn a_sign_out_that_does_not_go_ahead_keeps_a_pending_root() {
        let host = AuthHost::new();
        host.load("plan");
        let connected = host.catalog.connect("/").unwrap();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        let (events, mut received) = mpsc::channel(32);
        let endpoint = agent.find_endpoint("plan").unwrap();
        let mut pending = agent.session_pair();
        pending.endpoint = endpoint;
        agent.set_pending(Some(pending));
        agent.sync_catalog(&events).await;
        while received.try_recv().is_ok() {}
        for (first, idle) in [(10, true), (20, false)] {
            let preview = AuthCommand::PreviewLogout {
                request: RequestId(first),
                names: vec!["plan".into()],
            };
            let logout = crate::endpoints::testing::logout(first + 1, "plan");
            for command in [preview, logout] {
                let request = command.request();
                let command = ClientCommand::SubscriptionAuth { command };
                if idle {
                    agent.idle_command(command, &events).await;
                } else {
                    agent.on_command(Some(command), &events).await;
                }
                let AgentEvent::SubscriptionAuth { event } = received.recv().await.unwrap() else {
                    panic!("expected sign-out response")
                };
                assert_eq!(event.request, request);
                assert!(matches!(event.outcome, AuthOutcome::LogoutNeeds { .. }));
                assert_eq!(agent.endpoint_name(), "env");
                assert_eq!(agent.next_endpoint(), endpoint);
                assert!(agent.settings.pending.is_some());
                assert!(agent.signing_out.is_none());
                assert!(host.calls.lock().unwrap().is_empty());
                assert!(host.catalog.view().ready.iter().any(|c| c.name == "plan"));
                assert!(received.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_sign_out_names_every_agent_that_answers_busy_once_per_account() {
        let mut leaves = Vec::new();
        let mut on = |name: &str, account: &str| {
            let (leave, asked) = mpsc::unbounded_channel();
            leaves.push(asked);
            OnAccount {
                agent: name.to_owned(),
                effective: WayOrigin {
                    account: account.to_owned(),
                    provider: None,
                    billing: None,
                    model: String::new(),
                    effort: Effort::Medium,
                },
                bound: Some(account.to_owned()),
                working: false,
                leave: Some(leave),
            }
        };
        let agents = vec![
            on("coder", "team"),
            on("reviewer", "plan"),
            on("worker", "plan"),
        ];
        let busy = futures::future::join_all(leaves.iter_mut().map(async |asked| {
            let leave = asked.recv().await.unwrap();
            let (result, rx) = tokio::sync::oneshot::channel();
            leave.start.send(rx).unwrap();
            result.send(Left::Busy).unwrap();
        }));
        let names = ["plan".to_owned(), "team".to_owned()];
        let (refused, _) = tokio::join!(
            Agent::followers(&names, agents, None, None, DepartureKind::Logout),
            busy
        );
        assert_eq!(
            refused.problem.as_deref(),
            Some(
                "reviewer and worker are working on plan. Try again once they're done. coder is working on team. Try again once it's done."
            )
        );
    }
    #[tokio::test]
    async fn logout_and_root_selection_cannot_both_claim_the_same_generation() {
        let host = AuthHost::new();
        host.load("b");
        let connected = host.catalog.connect("/").unwrap();
        let mut root = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_endpoint_host(host.clone());
        let (events, mut received) = mpsc::channel(64);
        let logout = host.catalog.begin_logout("b").unwrap();
        root.change_settings(Some("b".to_owned()), None, None, &events)
            .await;
        assert_eq!(root.endpoint_name(), "env");
        assert!(root.settings.pending.is_none());
        let mut refused = false;
        while let Ok(event) = received.try_recv() {
            assert!(!matches!(event, AgentEvent::SettingsChanged { .. }));
            refused |= matches!(event, AgentEvent::Rejected { ref reason, .. } if reason.contains("being updated") && reason.contains("choose another account"));
        }
        assert!(refused);
        let mut removed = host.catalog.view();
        removed.ready.retain(|connection| connection.name != "b");
        removed.endpoints.retain(|endpoint| endpoint.name != "b");
        logout.publish(removed);
        root.change_settings(Some("b".to_owned()), None, None, &events)
            .await;
        assert_eq!(root.endpoint_name(), "env");
        assert!(root.settings.pending.is_none());
        host.load("b");
        root.sync_catalog(&events).await;
        root.change_settings(Some("b".to_owned()), None, None, &events)
            .await;
        assert!(root.settings.pending.is_some());
        assert!(matches!(
            host.catalog.begin_logout("b"),
            Err(crate::endpoints::generation::Unavailable::RootBound)
        ));
        root.apply_pending_binding().unwrap();
        assert_eq!(root.endpoint_name(), "b");
        assert!(matches!(
            host.catalog.begin_logout("b"),
            Err(crate::endpoints::generation::Unavailable::RootBound)
        ));
        host.load("b");
        assert!(matches!(
            host.catalog.begin_logout("b"),
            Err(crate::endpoints::generation::Unavailable::RootBound)
        ));
        root.sync_catalog(&events).await;
        assert!(root.provider().generation().unwrap().admit().is_ok());
        let replacing = host.catalog.begin("b").unwrap();
        let mut unavailable = host.catalog.view();
        unavailable
            .ready
            .retain(|connection| connection.name != "b");
        unavailable
            .unavailable
            .push(crate::agents::endpoints::Unavailable {
                name: "b".to_owned(),
                reason: "saved, not ready".to_owned(),
                provider: Some(crate::endpoints::ProviderKind::Anthropic),
            });
        replacing.publish(unavailable);
        assert!(matches!(
            host.catalog.begin_logout("b"),
            Err(crate::endpoints::generation::Unavailable::RootBound)
        ));
        host.load("b");
        root.sync_catalog(&events).await;
        assert!(matches!(
            host.catalog.begin_logout("b"),
            Err(crate::endpoints::generation::Unavailable::RootBound)
        ));
    }

    fn recovered(model: &str) -> Step {
        use crate::provider::ProviderEvent as Event;
        Step::from(vec![
            Ok(Event::MessageStart {
                id: None,
                model: model.to_owned(),
                usage: Default::default(),
                iterations: Vec::new(),
                diagnostics: None,
            }),
            Ok(Event::BlockStart {
                index: 0,
                block: wisp_protocol::ContentBlock::Text {
                    text: "recovered".to_owned(),
                },
            }),
            Ok(Event::BlockStop { index: 0 }),
            Ok(Event::MessageDelta {
                stop_reason: Some(wisp_protocol::StopReason::EndTurn),
                stop_details: None,
                usage: Default::default(),
                iterations: Vec::new(),
                diagnostics: None,
            }),
            Ok(Event::MessageStop),
        ])
    }

    fn auth_failure() -> Step {
        Step::from(vec![Err(crate::provider::ProviderError::new(
            wisp_protocol::ErrorKind::Auth,
            "synthetic expired sign-in",
        ))])
    }

    #[test]
    fn a_childs_auth_failure_after_its_provider_goes_off_is_not_a_sign_in_failure() {
        let host = AuthHost::new();
        let provider = Fake::with(
            Knobs {
                kind: Some(ProviderKind::Gemini),
                ..Knobs::default()
            },
            [],
        );
        let mut child = Agent::new(provider, crate::agent::default_session())
            .with_path(wisp_protocol::AgentPath::new("/worker"))
            .with_endpoint_catalog(Some(host.catalog.clone()));
        for removed in [false, true] {
            host.catalog
                .set_providers_off(std::collections::BTreeMap::from([(
                    "gemini".to_owned(),
                    removed,
                )]));
            let outcome = child.failed(
                wisp_protocol::ErrorKind::Auth,
                "signed out in another window".into(),
            );
            assert!(
                matches!(outcome, wisp_protocol::TurnOutcome::Error { kind: wisp_protocol::ErrorKind::Other, message, .. } if message == crate::plugin::registry::off_words("gemini", removed))
            );
        }
        let outcome = child.failed(wisp_protocol::ErrorKind::Network, "connection lost".into());
        assert!(
            matches!(outcome, wisp_protocol::TurnOutcome::Error { kind: wisp_protocol::ErrorKind::Network, message, .. } if message == "connection lost")
        );
        host.catalog.set_providers_off(Default::default());
        let outcome = child.failed(
            wisp_protocol::ErrorKind::Auth,
            "synthetic expired sign-in".into(),
        );
        assert!(
            matches!(outcome, wisp_protocol::TurnOutcome::Error { kind: wisp_protocol::ErrorKind::Auth, message, .. } if message == "synthetic expired sign-in")
        );
    }

    #[tokio::test]
    async fn idle_child_without_auth_host_adopts_reauth_and_uses_the_replacement() {
        let host = AuthHost::new();
        host.load("plan");
        let connected = host.catalog.connect("/worker").unwrap();
        let mut child = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "plan")
            .with_path(wisp_protocol::AgentPath::new("/worker"))
            .with_endpoint_catalog(Some(host.catalog.clone()));
        assert!(child.queue.endpoints.is_none());
        let (events, _received) = mpsc::channel(128);
        let (_commands, mut commands) = mpsc::channel(8);
        let mut used = Vec::new();
        for sign_in in [
            |host: &AuthHost| host.load("plan"),
            |host: &AuthHost| host.elsewhere(&[], &["plan"]),
        ] {
            let old = child.provider().clone();
            let replacement = Fake::new([recovered(crate::agent::DEFAULT_MODEL)]);
            *host.next_provider.lock().unwrap() = Some(replacement.clone());
            sign_in(&host);
            child.sync_catalog(&events).await;
            assert!(old.generation().unwrap().admit().is_err());
            assert!(matches!(
                child
                    .run_turn("next request".to_owned(), &mut commands, &events)
                    .await,
                Some(wisp_protocol::TurnOutcome::Completed { .. })
            ));
            used.push(replacement);
        }
        for replacement in used {
            assert_eq!(replacement.sent().len(), 1);
        }
        assert!(
            matches!(host.catalog.begin_logout("plan"), Err(crate::endpoints::generation::Unavailable::Bound(ref paths)) if paths == &["/worker"])
        );
    }

    #[tokio::test]
    async fn reauthorization_repairs_a_failed_alias_with_uncommitted_kernel_mail() {
        let host = AuthHost::new();
        *host.next_provider.lock().unwrap() = Some(Fake::new([auth_failure()]));
        host.load("plan");
        let connected = host.catalog.connect("/").unwrap();
        let mut root = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "plan")
            .with_endpoint_host(host.clone());
        let (events, mut received) = mpsc::channel(256);
        root.mail_sender()
            .send(crate::agent::Mail {
                id: wisp_protocol::MailId("waiting".to_owned()),
                from: wisp_protocol::AgentPath::new("/worker"),
                to: wisp_protocol::AgentPath::root(),
                kind: wisp_protocol::MailKind::Report,
                wake: true,
                text: "waiting-kernel-mail".to_owned(),
                checklist_spans: Vec::new(),
            })
            .unwrap();
        root.accept_mail(&events).await;
        let (_commands, mut commands) = mpsc::channel(8);
        root.serve_turn(
            Vec::new(),
            None,
            Some(wisp_protocol::TurnOrigin::Mail),
            &mut commands,
            &events,
        )
        .await;
        assert_eq!(root.inbox.waiting_mail().count(), 1);
        let repaired = Fake::new([recovered(crate::agent::DEFAULT_MODEL)]);
        *host.next_provider.lock().unwrap() = Some(repaired.clone());
        for command in [
            AuthCommand::Start {
                request: RequestId(1),
                provider: SubscriptionProvider::ChatGpt,
                alias: Some("plan".to_owned()),
                reauthorize: true,
            },
            AuthCommand::Finish {
                request: RequestId(2),
                login: RequestId(1),
                response: None,
                alias: None,
            },
        ] {
            root.auth_command(command, &events).await;
            let done = root.queue.done().await;
            root.finish(done, &events).await;
        }
        assert!(root.inbox.mail_stirs());
        root.serve_turn(
            Vec::new(),
            None,
            Some(wisp_protocol::TurnOrigin::Mail),
            &mut commands,
            &events,
        )
        .await;
        assert!(
            serde_json::to_string(
                &repaired
                    .sent()
                    .iter()
                    .map(|s| &s.messages)
                    .collect::<Vec<_>>()
            )
            .unwrap()
            .contains("waiting-kernel-mail")
        );
        assert_eq!(root.inbox.waiting_mail().count(), 0);
        let mut outcomes = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let AgentEvent::TurnEnded { outcome, .. } = event {
                outcomes.push(outcome);
            }
        }
        assert!(matches!(
            &outcomes[..],
            [
                wisp_protocol::TurnOutcome::Error { .. },
                wisp_protocol::TurnOutcome::Completed { .. }
            ]
        ));
    }

    #[tokio::test]
    async fn reauth_keeps_old_and_new_connection_redactions_in_root_and_child_logs() {
        let host = AuthHost::new();
        let secrets = [
            "sk-CANARY-old-catalog-credential",
            "sk-CANARY-learned-catalog-credential",
            "sk-CANARY-rotated-catalog-credential",
        ];
        let publish = |secret: &str| {
            let change = host.catalog.begin("plan").unwrap();
            let mut view = host.catalog.view();
            view.ready.retain(|connection| connection.name != "plan");
            let mut connection = crate::agents::testing::connection("plan", None);
            connection.context.redactions = crate::session::Redactions::new([secret.to_owned()]);
            view.ready.push(connection);
            change.publish(view);
        };
        crate::session::register_secrets([secrets[0].to_owned()]);
        publish(secrets[0]);
        let connected = host.catalog.connect("/").unwrap();
        let context = connected
            .ready
            .iter()
            .find(|connection| connection.name == "env")
            .unwrap()
            .context
            .clone();
        let store = crate::session::MemoryStore::default();
        let mut agent = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_log(
                crate::session::SessionLog::new(Box::new(store.clone()), "redactions"),
                context.clone(),
            )
            .with_endpoint_host(host.clone());
        let (events, _received) = mpsc::channel(64);
        agent.start_log(&events).await;
        for secret in &secrets[1..] {
            publish(secret);
            agent.sync_catalog(&events).await;
        }
        let connected = host.catalog.connect("/worker").unwrap();
        let mut child = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "env")
            .with_path(wisp_protocol::AgentPath::new("/worker"))
            .with_log(
                crate::session::SessionLog::new(Box::new(store.clone()), "child-redactions"),
                context,
            );
        child.start_log(&events).await;
        for mut logged in [agent, child] {
            assert_tool_output_redacted(&mut logged, &events, &store, &secrets).await;
        }
    }
    #[tokio::test]
    async fn active_saved_not_ready_rejects_new_input_until_reload_or_switch() {
        for switch in [false, true] {
            let host = AuthHost::new();
            host.load("plan");
            let connected = host.catalog.connect("/").unwrap();
            let mut agent = Agent::new(connected.provider, crate::agent::default_session())
                .with_connections(connected.ready, connected.unavailable, "plan")
                .with_endpoint_host(host.clone());
            let changing = host.catalog.begin("plan").unwrap();
            let mut view = host.catalog.view();
            view.ready.retain(|connection| connection.name != "plan");
            view.unavailable
                .push(crate::agents::endpoints::Unavailable {
                    name: "plan".to_owned(),
                    reason: "saved, not usable yet".to_owned(),
                    provider: Some(crate::endpoints::ProviderKind::Anthropic),
                });
            changing.publish(view);
            let (events, mut received) = mpsc::channel(64);
            agent.sync_catalog(&events).await;
            assert!(
                agent
                    .binding_fault
                    .as_ref()
                    .is_some_and(|reason| reason.contains("/account OTHER"))
            );
            assert_eq!(
                agent.find_endpoint("plan").unwrap_err(),
                "account \"plan\" is unavailable: saved, not usable yet"
            );
            assert!(
                agent
                    .idle_command(
                        wisp_protocol::ClientCommand::send("unavailable-input", "Work"),
                        &events
                    )
                    .await
                    .is_none()
            );
            assert_eq!(agent.inbox.len(), 0);
            assert_eq!(agent.turns, 0);
            let mut refused = false;
            while let Ok(event) = received.try_recv() {
                refused |= matches!(event, AgentEvent::Rejected { id: Some(ref id), ref reason, .. } if id.as_str() == "unavailable-input" && reason.contains("plan") && reason.contains("reload"));
            }
            assert!(refused);
            if switch {
                agent
                    .change_settings(Some("env".to_owned()), None, None, &events)
                    .await;
            } else {
                host.load("plan");
                agent.sync_catalog(&events).await;
                assert!(agent.binding_fault.is_none());
            }
            assert!(
                agent
                    .idle_command(
                        wisp_protocol::ClientCommand::send("recovered-input", "Work"),
                        &events
                    )
                    .await
                    .is_some()
            );
        }
    }
    #[tokio::test]
    async fn a_switch_to_a_name_the_list_lacks_fetches_it_once_before_the_verdict_and_reads_it() {
        use crate::agent::testing::Caps;
        use crate::models::list::tests::{claude_entry, claude_list};
        use crate::provider::Provider;
        use crate::provider::anthropic::capabilities;
        let entry = |id: &str| claude_entry(id, "opus", 1_000_000);
        let mut short = entry("claude-opus-7");
        for level in ["xhigh", "max"] {
            short["capabilities"]["effort"][level] = serde_json::json!({ "supported": false });
        }
        let list = |entries: &[serde_json::Value]| Some(Arc::new(claude_list(entries)));
        let own = entry("claude-opus-5-5");
        let provider = Fake::with(
            Knobs {
                caps: Some(Caps::Fixed(capabilities::row("claude-opus-5-5"))),
                list: list(std::slice::from_ref(&own)),
                fresh: list(&[own.clone(), entry("claude-opus-6"), short.clone()]),
                ..Knobs::default()
            },
            [],
        );
        let host = AuthHost::new();
        *host.next_provider.lock().unwrap() = Some(provider.clone());
        host.load("plan");
        let folder = tempfile::tempdir().unwrap();
        let catalog = host.catalog.clone().with_lists(Some(folder.path().into()));
        let connected = catalog.connect("/").unwrap();
        let mut root = Agent::new(connected.provider, crate::agent::default_session())
            .with_connections(connected.ready, connected.unavailable, "plan")
            .with_endpoint_catalog(Some(catalog));
        let (events, mut received) = mpsc::channel(256);
        let mut switch = async |model: &str, effort| {
            let model = Some(model.to_owned());
            root.change_settings(None, model, effort, &events).await;
            root.sync_catalog(&events).await;
            let mut seen = Vec::new();
            while let Ok(event) = received.try_recv() {
                seen.push(event);
            }
            seen
        };
        assert!(
            provider
                .capabilities("claude-opus-7")
                .unwrap()
                .takes_effort(Effort::Max)
        );
        let refused = switch("claude-opus-7", Some(Effort::Max)).await;
        let words = "claude-opus-7 doesn't take effort max; it takes low, medium, high";
        assert!(format!("{refused:?}").contains(words), "{refused:?}");
        assert_eq!(provider.refreshes(), 1);
        let warned = |events: &[AgentEvent]| {
            events.iter().any(|e| matches!(e, AgentEvent::SettingsChanged { changes, .. } if changes.iter().any(|c| !c.warnings.is_empty())))
        };
        let shown = |event: &AgentEvent| match event {
            AgentEvent::EndpointsChanged { endpoints } => endpoints
                .iter()
                .any(|e| e.models.iter().any(|m| m.id == "claude-opus-6")),
            _ => false,
        };
        assert!(refused.iter().any(shown));
        assert!(!format!("{refused:?}").contains("EndpointSwitch"));
        let first = switch("claude-opus-6", None).await;
        assert_eq!((provider.refreshes(), warned(&first)), (1, false));
        let missing = switch("claude-zzz-9-9", None).await;
        assert_eq!((provider.refreshes(), warned(&missing)), (2, true));
        switch("claude-opus-6", None).await;
        let again = switch("claude-zzz-9-9", None).await;
        assert_eq!((provider.refreshes(), warned(&again)), (2, true));

        use crate::agent::testing::{B, NEW_GEMINI, done, gemini_list, turn};
        for effort in [None, Some(Effort::Max)] {
            let first = Fake::with(
                Knobs {
                    caps: Some(Caps::Fixed(capabilities::row("claude-opus-5-5"))),
                    list: list(&[entry("claude-opus-7")]),
                    ..Knobs::default()
                },
                [],
            );
            let backup = Fake::with(
                Knobs {
                    caps: Some(Caps::Fixed(capabilities::row("claude-opus-5-5"))),
                    list: list(std::slice::from_ref(&own)),
                    fresh: list(std::slice::from_ref(&short)),
                    ..Knobs::default()
                },
                [done(&[B::Text("Done")])],
            );
            let host = AuthHost::new();
            *host.next_provider.lock().unwrap() = Some(first.clone());
            host.load("first");
            *host.next_provider.lock().unwrap() = Some(backup.clone());
            host.load("backup");
            let catalog = host.catalog.clone().with_lists(Some(folder.path().into()));
            let connected = catalog.connect("/").unwrap();
            let mut agent = Agent::new(
                first,
                wisp_protocol::SessionConfig {
                    model: "claude-opus-7".into(),
                    effort: Effort::Max,
                    ..crate::agent::default_session()
                },
            )
            .with_connections(connected.ready, connected.unavailable, "first")
            .with_endpoint_catalog(Some(catalog));
            let (events, mut received) = mpsc::channel(128);
            agent
                .change_settings(Some("backup".into()), None, effort, &events)
                .await;
            assert_eq!(backup.refreshes(), 1);
            let target = agent.next_pair();
            assert_eq!(target.model, "claude-opus-7");
            if effort.is_none() {
                assert_eq!(
                    (agent.connection_name(target.endpoint), target.effort),
                    ("backup", Effort::High)
                );
                let (outcome, _) = turn(&mut agent, "Run there.", &[]).await;
                assert!(matches!(
                    outcome,
                    wisp_protocol::TurnOutcome::Completed { .. }
                ));
                assert_eq!(backup.sent()[0].session.effort, Effort::High);
            } else {
                assert_eq!(
                    (agent.connection_name(target.endpoint), target.effort),
                    ("first", Effort::Max)
                );
                let mut refusal = None;
                while let Ok(event) = received.try_recv() {
                    if let AgentEvent::Rejected { reason, .. } = event {
                        refusal = Some(reason);
                    }
                }
                assert_eq!(refusal.as_deref(), Some(words));
            }
        }

        let high = "gemini-4-carbon-high";
        let medium = "gemini-4-carbon-medium";
        for (named, effort, expected, adds) in [
            (Some(NEW_GEMINI), None, NEW_GEMINI, false),
            (Some(NEW_GEMINI), None, NEW_GEMINI, true),
            (None, Some(Effort::Medium), medium, true),
            (None, Some(Effort::High), high, true),
        ] {
            let stale = gemini_list(&[high]);
            let provider = Fake::with(
                Knobs {
                    kind: Some(ProviderKind::Gemini),
                    caps: Some(Caps::Fn(crate::provider::gemini::model_capabilities)),
                    list: Some(stale.clone()),
                    fresh: Some(if adds {
                        gemini_list(&[expected])
                    } else {
                        stale
                    }),
                    ..Knobs::default()
                },
                [done(&[B::Text("Done")])],
            );
            let host = AuthHost::new();
            *host.next_provider.lock().unwrap() = Some(provider.clone());
            host.load("gem");
            let catalog = host.catalog.clone().with_lists(Some(folder.path().into()));
            let connected = catalog.connect("/").unwrap();
            let mut agent = Agent::new(
                provider.clone(),
                wisp_protocol::SessionConfig {
                    model: high.into(),
                    effort: Effort::High,
                    ..crate::agent::default_session()
                },
            )
            .with_connections(connected.ready, connected.unavailable, "gem")
            .with_endpoint_catalog(Some(catalog));
            let (events, mut received) = mpsc::channel(128);
            for _ in 0..2 {
                agent
                    .change_settings(None, named.map(str::to_owned), effort, &events)
                    .await;
                assert_eq!(agent.next_pair().model, if adds { expected } else { high });
                let mut reason = None;
                while let Ok(event) = received.try_recv() {
                    if let AgentEvent::Rejected { reason: line, .. } = event {
                        reason = Some(line);
                    }
                }
                assert_eq!(reason.is_none(), adds, "{reason:?}");
            }
            if adds {
                let (outcome, _) = turn(&mut agent, "Run there.", &[]).await;
                assert!(matches!(
                    outcome,
                    wisp_protocol::TurnOutcome::Completed { .. }
                ));
                assert_eq!(provider.sent()[0].session.model, expected);
            }
            assert_eq!(provider.refreshes(), usize::from(expected != high));
            assert!(provider.model_list().unwrap().find(high).is_some());
        }
    }

    #[test]
    fn departure_never_crosses_between_antigravity_and_ordinary_accounts() {
        let [(claude_kind, claude), (agy_kind, agy_plan)] = sides(false);
        let (first, _) = fake_on("first", claude_kind, claude, None);
        let (agy, _) = fake_on("agy", agy_kind, agy_plan, None);
        let (agy2, _) = fake_on("agy2", agy_kind, agy_plan, None);
        let agent = |ready: Vec<crate::agent::Connection>, active: &str| {
            let provider = ready
                .iter()
                .find(|c| c.name == active)
                .unwrap()
                .provider
                .clone();
            let built = Agent::new(provider, crate::agent::default_session());
            built.with_connections(ready, Vec::new(), active)
        };

        let ordinary = agent(vec![first.clone(), agy.clone()], "first");
        let plan = ordinary.departure(&["first".into()], None);
        assert_eq!(plan.dest, None);
        assert!(plan.ways.is_empty());

        let external = agent(vec![agy.clone(), first.clone()], "agy");
        let plan = external.departure(&["agy".into()], None);
        assert_eq!(plan.dest, None);
        assert!(plan.ways.is_empty());

        let renamed = agent(vec![agy, first, agy2], "agy");
        let plan = renamed.departure(&["agy".into()], None);
        assert_eq!(plan.dest.as_deref(), Some("agy2"));
        assert!(plan.ways.is_empty());

        let off = |kind: ProviderKind| {
            std::collections::BTreeMap::from([(kind.as_str().to_owned(), false)])
        };
        let refusal = ordinary
            .provider_refusal(&off(ProviderKind::Anthropic), ordinary.endpoint)
            .unwrap_err();
        assert_eq!(
            refusal.line,
            "No other account for this chat to go to. Add one first (/login)."
        );
        assert!(refusal.ways.is_empty());

        let refusal = external
            .provider_refusal(&off(ProviderKind::Antigravity), external.endpoint)
            .unwrap_err();
        assert_eq!(
            refusal.line,
            "This chat stays on Antigravity. Turn Antigravity off from another chat."
        );
        assert!(refusal.ways.is_empty());
    }

    #[tokio::test]
    async fn antigravity_chat_explains_how_to_restore_its_account_when_only_ordinary_remain() {
        let open = |chat_external: bool, mut rest: Vec<crate::agent::Connection>| {
            let [(start_kind, start_bill), (other_kind, other_bill)] = sides(chat_external);
            rest.push(fake_on("other-spare", other_kind, other_bill, None).0);
            let (source, _) = fake_on("source", start_kind, start_bill, None);
            (chat_on(source, rest, chat_external), start_kind)
        };
        let gone = "This chat stays on Antigravity, and source is gone. Add it back with: wisp account add source --provider antigravity";
        let not_ready =
            "This chat stays on Antigravity, and source isn't ready: agy not found on PATH";

        for chat_external in [false, true] {
            let (mut chat, _) = open(chat_external, Vec::new());
            chat.host.elsewhere(&["source"], &[]);
            chat.sync().await;
            if chat_external {
                assert_eq!(chat.agent.binding_problem(), Some(gone));
                assert_eq!(chat.agent.find_endpoint("source").unwrap_err(), gone);
            } else {
                assert_eq!(
                    chat.agent.binding_problem(),
                    Some("source was signed out in another window.")
                );
                assert_eq!(
                    chat.agent.find_endpoint("source").unwrap_err(),
                    "source is gone; /account chooses another."
                );
            }
            chat.agent.lose_account("source", &chat.events).await;
            while chat.received.try_recv().is_ok() {}
            let lost = if chat_external {
                gone
            } else {
                "No account is left; sign in to one first."
            };
            assert_eq!(chat.agent.binding_problem(), Some(lost));

            let (mut chat, start_kind) = open(chat_external, Vec::new());
            let mut view = chat.host.catalog.view();
            view.ready.retain(|c| c.name != "source");
            view.unavailable
                .push(crate::agents::endpoints::Unavailable {
                    name: "source".to_owned(),
                    reason: "agy not found on PATH".to_owned(),
                    provider: Some(start_kind),
                });
            chat.host.write(&view, &[]);
            chat.sync().await;
            if chat_external {
                assert_eq!(chat.agent.binding_problem(), Some(not_ready));
                assert_eq!(chat.agent.find_endpoint("source").unwrap_err(), not_ready);
            } else {
                assert_eq!(
                    chat.agent.binding_problem(),
                    Some(
                        "account \"source\" is unavailable; reload it or choose another account (/account OTHER)"
                    )
                );
                assert_eq!(
                    chat.agent.find_endpoint("source").unwrap_err(),
                    "account \"source\" is unavailable: agy not found on PATH"
                );
            }
        }

        for (alias, provider, reason, expected) in [
            (
                "agy-other",
                ProviderKind::Antigravity,
                "agy not found on PATH",
                "This chat stays on Antigravity, and agy-other isn't ready: agy not found on PATH",
            ),
            (
                "source",
                ProviderKind::Anthropic,
                "ANTHROPIC_API_KEY is not set",
                gone,
            ),
        ] {
            let (mut chat, _) = open(true, Vec::new());
            let mut view = chat.host.catalog.view();
            view.ready.retain(|c| c.name != "source");
            view.unavailable
                .push(crate::agents::endpoints::Unavailable {
                    name: alias.to_owned(),
                    reason: reason.to_owned(),
                    provider: Some(provider),
                });
            chat.host.write(&view, &[]);
            chat.sync().await;
            assert_eq!(chat.agent.binding_problem(), Some(expected), "{alias}");
            assert_eq!(
                chat.agent.find_endpoint("source").unwrap_err(),
                expected,
                "{alias}"
            );
        }

        let [(agy_kind, agy_bill), _] = sides(true);
        let (same_spare, _) = fake_on("same-spare", agy_kind, agy_bill, None);
        let (mut chat, _) = open(true, vec![same_spare]);
        chat.host.elsewhere(&["source"], &[]);
        chat.sync().await;
        assert_eq!(chat.agent.endpoint_name(), "same-spare");
        assert_eq!(chat.agent.binding_problem(), None);
        assert_eq!(
            chat.agent.find_endpoint("source").unwrap_err(),
            "source is gone; /account chooses another."
        );

        let (mut child, _) = open(true, Vec::new());
        let worker = wisp_protocol::AgentPath::new("/worker");
        child.agent = child.agent.with_path(worker);
        child.host.elsewhere(&["source"], &[]);
        child.sync().await;
        assert_eq!(
            child.agent.binding_problem(),
            Some("source is gone; /account chooses another.")
        );
        assert_eq!(
            child.agent.find_endpoint("source").unwrap_err(),
            "source is gone; /account chooses another."
        );
    }
}
