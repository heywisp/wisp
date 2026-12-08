use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;

use super::{Agent, PairState, send_scrubbed_with_owners};
use crate::provider::pair_features;
use crate::resume::{
    LatestMail, ModelRow, apply_latest_mail, latest_mail, model_row, transcript_with_latest,
};
use crate::session::{PageRanges, Tail, TailNow};
use tokio::sync::mpsc;
use wisp_protocol::log::{LogEvent, LogRecord};
use wisp_protocol::{
    AgentEvent, EARLIER_NOT_NEXT, InputId, NextTurn, Now, Pair, RequestId, Returned, ReturnedImage,
    SecretRequestEnd, SessionView, WINDOW_INPUT_ID_PREFIX,
};

pub(super) const UNREAD: &str = "couldn't read the session log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Leaving {
    Closed,
    Ending,
    TakenOver,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Full,
    Tail,
    Page,
}

impl Agent {
    pub fn view(&self, records: &[LogRecord]) -> SessionView {
        let latest = latest_mail(records);
        self.view_builder(Part::Full)(records, &latest, None)
    }

    fn view_builder(
        &self,
        part: Part,
    ) -> impl FnOnce(&[LogRecord], &LatestMail, Option<&Tail>) -> SessionView + Send + 'static {
        let page = part == Part::Page;
        let returned = self
            .returned_inputs()
            .iter()
            .filter(|_| !page)
            .map(|input| Returned {
                id: Some(input.id.clone()),
                text: input.text.clone(),
                images: input
                    .images
                    .iter()
                    .map(|image| ReturnedImage {
                        data: image.data.data.clone(),
                        width: image.image.width,
                        height: image.image.height,
                    })
                    .collect(),
                missing: input.missing.len(),
            })
            .collect();
        let toolbox = self.toolbox().clone();
        let offer = (!page).then(|| self.retry_offer()).flatten();
        let pairs = if page {
            Default::default()
        } else {
            self.restored_pairs()
        };
        let suffix = if page {
            Vec::new()
        } else {
            let mut suffix = self.restored_processes();
            suffix.push(self.context_now());
            suffix
        };
        let endpoint = self.endpoint_name().to_owned();
        let home = self.secret_check_home();
        let live_todos = !page && self.external() && !self.todos.is_empty();
        let checklist = (part == Part::Tail || live_todos).then(|| self.todos.clone());
        move |records, latest, tail| {
            let (first, start) = tail.map_or_else(
                || {
                    (
                        0,
                        records
                            .iter()
                            .find(|record| !crate::resume::carried(&record.event))
                            .map(|record| &record.event),
                    )
                },
                |tail| tail_start(records, tail),
            );
            let mut events = transcript_with_latest(
                records,
                latest,
                &toolbox,
                offer,
                home.as_deref(),
                first,
                tail,
            );
            events.retain(|event| {
                if page && matches!(event, AgentEvent::TodosUpdated { call_id: None, .. }) {
                    return false;
                }
                let AgentEvent::FeatureStateChanged {
                    endpoint,
                    model,
                    feature,
                    state,
                } = event
                else {
                    return true;
                };
                !pair_features().any(|pair| pair == *feature)
                    || pairs.get(&(endpoint.clone(), model.clone(), *feature))
                        == Some(&PairState::from(*state))
            });
            events.extend(suffix);
            if let Some(items) = checklist.filter(|_| tail.is_some() || live_todos) {
                events.push(AgentEvent::TodosUpdated {
                    call_id: None,
                    items,
                });
            }
            let started = start.and_then(|event| match event {
                LogEvent::SessionStarted {
                    endpoint_name,
                    model,
                    effort,
                    ..
                } => Some(Pair {
                    endpoint: endpoint_name.clone().unwrap_or(endpoint),
                    model: model.clone(),
                    effort: *effort,
                }),
                LogEvent::SettingsChanged {
                    endpoint_name,
                    model,
                    effort,
                    ..
                } if tail.is_some() => Some(Pair {
                    endpoint: endpoint_name.clone().unwrap_or_default(),
                    model: model.clone(),
                    effort: *effort,
                }),
                _ => None,
            });
            SessionView {
                events,
                returned,
                input_ids: if page { Vec::new() } else { input_ids(records) },
                retried_on: retried_on(&records[first..], started.as_ref()),
                started,
                earlier: tail.map(|tail| tail.before),
                pages: tail.is_some(),
            }
        }
    }
}

fn tail_start<'a>(records: &'a [LogRecord], tail: &Tail) -> (usize, Option<&'a LogEvent>) {
    let first = tail.ranges.last().map_or(0, |range| {
        records.partition_point(|record| record.seq < range.start)
    });
    let start = records[..first]
        .iter()
        .map(|record| &record.event)
        .rfind(|event| matches!(model_row(event), ModelRow::Settings(_, true)));
    (first, start)
}

fn tail_supported(records: &[LogRecord], tail: &Tail, cut: u64) -> bool {
    let (first, start) = tail_start(records, tail);
    !matches!(
        start,
        Some(LogEvent::SessionStarted {
            endpoint_name: None,
            ..
        })
    ) && !records[first..]
        .iter()
        .take_while(|record| record.seq < cut)
        .any(|record| {
            matches!(
                &record.event,
                LogEvent::TurnStarted {
                    retry_of: Some(_),
                    model: None,
                    ..
                } | LogEvent::TurnStarted {
                    retry_of: Some(_),
                    effort: None,
                    ..
                } | LogEvent::TurnStarted {
                    retry_of: Some(_),
                    endpoint_name: None,
                    ..
                }
            )
        })
}

fn retried_on(records: &[LogRecord], started: Option<&Pair>) -> BTreeMap<u64, Pair> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            LogEvent::TurnStarted {
                turn,
                retry_of: Some(_),
                model,
                effort,
                endpoint_name,
                ..
            } => {
                let endpoint = endpoint_name
                    .clone()
                    .or_else(|| started.map(|p| p.endpoint.clone()))?;
                let model = model.clone().or_else(|| started.map(|p| p.model.clone()))?;
                let effort = effort.or_else(|| started.map(|p| p.effort))?;
                Some((
                    *turn,
                    Pair {
                        endpoint,
                        model,
                        effort,
                    },
                ))
            }
            _ => None,
        })
        .collect()
}

pub fn input_ids(records: &[LogRecord]) -> Vec<String> {
    let mut ids = Vec::new();
    for record in records {
        visit_input_ids(&record.event, |id| ids.push(id.0.clone()));
    }
    ids
}

pub(crate) fn visit_input_ids(event: &LogEvent, mut visit: impl FnMut(&InputId)) {
    match event {
        LogEvent::TurnStarted {
            input_id, inputs, ..
        } => {
            input_id
                .iter()
                .chain(inputs.iter().map(|input| &input.id))
                .for_each(visit);
        }
        LogEvent::InputAccepted { id, .. } => visit(id),
        LogEvent::InputCommitted { inputs, .. } => {
            crate::resume::committed_inputs(inputs)
                .map(|input| &input.id)
                .for_each(visit);
        }
        _ => {}
    }
}

#[derive(Default)]
pub(super) struct Cut {
    pub(super) seq: Option<u64>,
    waiting: Vec<AgentEvent>,
}

impl Agent {
    pub fn now(&self) -> Now {
        Now {
            endpoint: self.endpoint_name().to_owned(),
            model: self.session.model.clone(),
            effort: self.session.effort,
            cache_ttl: self.cache_ttl_in_use(),
            next: self.next_turn(),
            endpoints: self.priced_endpoints(),
        }
    }

    pub fn next_turn(&self) -> Option<NextTurn> {
        let pending = self.pending_settings();
        let cache_ttl = self.next_cache_ttl_moves();
        if pending.is_none() && cache_ttl.is_none() {
            return None;
        }
        let (endpoint, model, effort) = match pending {
            Some((endpoint, model, effort)) => (
                (endpoint != self.endpoint_name()).then(|| endpoint.to_owned()),
                (model != self.session.model).then(|| model.to_owned()),
                (effort != self.session.effort).then_some(effort),
            ),
            None => (None, None, None),
        };
        Some(NextTurn {
            endpoint,
            model,
            effort,
            cache_ttl,
        })
    }

    pub(super) fn cut_view(&mut self) {
        self.view_cut.seq = self.log.as_ref().map(|(log, _)| {
            let mut log = log.lock();
            log.close_end(self.inbox.waiting_at_cut().map(|input| &input.id));
            log.next_seq()
        });
        self.view_cut.waiting = self.inbox.accepted_at_cut();
    }

    pub(super) async fn describe(
        &mut self,
        answers: RequestId,
        tail: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let cut = self.view_cut.seq.unwrap_or(0);
        let agents = self.agents.snapshot();
        let reader = self.log.as_ref().and_then(|(log, _)| {
            let log = log.lock();
            let read = log.store().reader(log.id(), log.next_seq())?;
            let ranged = self
                .view_cut
                .seq
                .filter(|_| tail && !self.external())
                .and_then(|cut| {
                    let agents = agents
                        .iter()
                        .filter(|agent| agent.state.is_live())
                        .map(|agent| &agent.path)
                        .collect::<Vec<_>>();
                    let active = (self.endpoint_name(), self.session.model.as_str());
                    let next = self
                        .pending_settings()
                        .map_or(active, |(endpoint, model, _)| (endpoint, model));
                    let tail = log.tail(
                        cut,
                        &TailNow {
                            agents: &agents,
                            pairs: &[active, next],
                        },
                    )?;
                    let range = log.store().ranges(log.id(), &tail.ranges)?;
                    Some((range, tail))
                });
            Some((read, ranged))
        });
        let part = if reader.as_ref().is_some_and(|(_, ranged)| ranged.is_some()) {
            Part::Tail
        } else {
            Part::Full
        };
        let build = self.view_builder(part);
        let mut waiting = self.view_cut.waiting.clone();
        let held = self.inbox.ids().map(|id| id.0.clone()).collect::<Vec<_>>();
        let mut pending = if reader.as_ref().is_some_and(|(_, ranged)| ranged.is_some()) {
            self.inbox
                .waiting_at_cut()
                .map(|input| input.id.0.clone())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let now = self.now();
        let mut state = vec![
            self.spend_snapshot(),
            self.context_now(),
            AgentEvent::AgentsSnapshot {
                request: None,
                agents,
            },
            self.catalog_now(),
            self.endpoints_now(),
        ];
        state.extend(self.agents.warm_now());
        state.extend(self.agents.live_processes());
        if !self.agents.in_tree() {
            state.extend(self.processes.started_events());
        }
        state.extend(self.posted_event());
        state.extend(self.open_box_events());
        let snapshot = move |mut records: Vec<LogRecord>, tail: Option<&Tail>| {
            let mut ids = input_ids(&records);
            let mut seen = ids.iter().cloned().collect::<BTreeSet<_>>();
            let membership = if let Some(tail) = tail {
                let highest = held
                    .iter()
                    .chain(tail.window_id.iter().map(|id| &id.0))
                    .filter_map(|id| {
                        let number =
                            InputId::highest_numbered(WINDOW_INPUT_ID_PREFIX, [id.as_str()]);
                        (number != 0).then_some((number, id))
                    })
                    .max_by_key(|(number, _)| *number);
                pending.extend(highest.map(|(_, id)| id.clone()));
                pending
            } else {
                held
            };
            ids.extend(membership.into_iter().filter(|id| seen.insert(id.clone())));
            let latest = latest_mail(&records);
            records.retain(|record| record.seq < cut);
            let mut view = build(&records, &latest, tail);
            for event in &mut waiting {
                apply_latest_mail(event, &latest);
            }
            view.input_ids = ids;
            view.events.extend(waiting);
            AgentEvent::SessionSnapshot {
                answers,
                view,
                now,
                state,
            }
        };
        if let Some((read, ranged)) = reader {
            self.describe_on_worker(answers, move || {
                if let Some((range, tail)) = ranged
                    && let Ok(rows) = range()
                    && tail_supported(&rows, &tail, cut)
                {
                    return Some(snapshot(rows, Some(&tail)));
                }
                read().ok().map(|records| snapshot(records, None))
            });
        } else {
            let records = match &self.log {
                Some((log, _)) => {
                    let log = log.lock();
                    log.store().read(log.id())
                }
                None => Ok(Vec::new()),
            };
            let event = match records {
                Ok(records) => snapshot(records, None),
                Err(_) => AgentEvent::refused(answers, UNREAD),
            };
            let home = self.secret_check_home();
            send_scrubbed_with_owners(events, event, home.as_deref(), &self.brief_owners()).await;
        }
    }

    pub(super) fn catalog_now(&self) -> AgentEvent {
        AgentEvent::CatalogChanged {
            catalog: self.catalog.clone(),
        }
    }

    pub(super) fn agents_snapshot(&self, request: Option<RequestId>) -> AgentEvent {
        AgentEvent::AgentsSnapshot {
            request,
            agents: self.agents.snapshot(),
        }
    }

    pub(super) async fn window_left(
        &mut self,
        events: &mpsc::Sender<AgentEvent>,
        leaving: Leaving,
    ) {
        self.slots_detached();
        if leaving != Leaving::Ending {
            self.agents.window_gone().await;
        }
        self.plan_usage.release(&self.session_id, None);
        self.detach(wisp_protocol::DetachReason::Disconnected, events)
            .await;
        if leaving == Leaving::TakenOver {
            self.screen_report = None;
        } else {
            self.screen = false;
            self.stop_requests(events).await;
            let how = match leaving {
                Leaving::Ending => SecretRequestEnd::Interrupted,
                _ => SecretRequestEnd::WindowGone,
            };
            self.close_box(how, None, events).await;
        }
    }

    pub(super) async fn window_opened(&mut self, events: &mpsc::Sender<AgentEvent>) {
        if self.screen {
            self.window_left(events, Leaving::TakenOver).await;
        }
        self.screen = true;
    }

    pub(crate) fn processes(&self) -> crate::jobs::Processes {
        self.processes.clone()
    }

    fn describe_on_worker(
        &mut self,
        request: RequestId,
        read: impl FnOnce() -> Option<AgentEvent> + Send + 'static,
    ) {
        self.queue.background(async move {
            let snapshot = tokio::task::spawn_blocking(move || read().map(Box::new))
                .await
                .ok()
                .flatten()
                .ok_or(());
            super::queue::Done::Session { request, snapshot }
        });
    }

    pub(super) fn describe_earlier<'a>(
        &'a mut self,
        answers: RequestId,
        before: u64,
        events: &'a mpsc::Sender<AgentEvent>,
    ) -> Pin<Box<impl Future<Output = ()> + 'a>> {
        Box::pin(self.describe_earlier_unboxed(answers, before, events))
    }

    async fn describe_earlier_unboxed(
        &mut self,
        answers: RequestId,
        before: u64,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let captured = {
            let capture = || {
                let (log, _) = self
                    .log
                    .as_ref()
                    .filter(|_| !self.external())
                    .ok_or(EARLIER_NOT_NEXT)?;
                let log = log.lock();
                let PageRanges { tail, letters } = log
                    .earlier(before)
                    .map_err(|()| UNREAD)?
                    .ok_or(EARLIER_NOT_NEXT)?;
                let cut = tail.ranges.last().ok_or(UNREAD)?.end;
                let ranged = |ranges: &[std::ops::Range<u64>]| {
                    log.store().ranges(log.id(), ranges).ok_or(UNREAD)
                };
                let page = ranged(&tail.ranges)?;
                let prefix = ranged(std::slice::from_ref(&(0..cut)))?;
                let letters = ranged(&letters)?;
                Ok::<_, &str>((tail, cut, page, prefix, letters))
            };
            capture()
        };
        let (tail, cut, page, prefix, letters) = match captured {
            Ok(readers) => readers,
            Err(reason) => {
                let home = self.secret_check_home();
                let event = AgentEvent::refused(answers, reason);
                send_scrubbed_with_owners(events, event, home.as_deref(), &self.brief_owners())
                    .await;
                return;
            }
        };
        let build = self.view_builder(Part::Page);
        self.describe_on_worker(answers, move || {
            let latest = latest_mail(&letters().ok()?);
            let rows = page().ok()?;
            let (rows, start) = if tail.before == 0 {
                (rows, None)
            } else if tail_supported(&rows, &tail, cut) {
                (rows, Some(&tail))
            } else {
                (prefix().ok()?, None)
            };
            let LogEvent::TurnEnded { turn, .. } = &rows.last()?.event else {
                return None;
            };
            (*turn == before).then(|| AgentEvent::HistoryPage {
                answers,
                view: build(&rows, &latest, start),
            })
        });
    }
}
