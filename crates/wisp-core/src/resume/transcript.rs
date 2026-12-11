use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use serde_json::Value;
use wisp_protocol::log::{Letters, LogEvent, LogRecord, LoggedBlock, LoggedInput, LoggedMessage};
use wisp_protocol::settings::{Layer, LoggedChange, Owner, SettingTarget, When};
use wisp_protocol::{
    AgentEvent, BlockKind, CacheEffect, ContentBlock, DeliveryMode, ErrorKind, Feature, HookChange,
    InputId, RebuildReason, RetryOffer, Role, TextSpan, TodoItem, TurnOutcome,
};

use super::{FeatureFact, feature_state, opening_of};
use crate::agent::state_event;
use crate::provider::{forms, quiet_end};
use crate::secrets::scan::{os_detection_home, scrub_shown, scrub_todos};
use crate::session::mirror::live_event;
use crate::session::{
    REDACTED, Redactions, Tail, compaction_terminal_message, held, hook_compaction_error_kind,
};
use crate::tool::Toolbox;

pub(crate) fn replayed(event: &LogEvent) -> Option<(u64, AgentEvent)> {
    match event {
        LogEvent::ToolCallRequested { turn, .. }
        | LogEvent::ToolCallStarted { turn, .. }
        | LogEvent::QuestionAsked { turn, .. }
        | LogEvent::QuestionClosed { turn, .. }
        | LogEvent::ToolCallFinished { turn, .. } => Some((*turn, live_event(event)?)),
        _ => None,
    }
}

pub(crate) type LatestMail = BTreeMap<InputId, (String, Vec<TextSpan>)>;

pub(crate) fn latest_mail(records: &[LogRecord]) -> LatestMail {
    let mut latest = LatestMail::new();
    let mut letters = Letters::default();
    for record in records {
        letters.see(&record.event);
        for input in input_rows(&record.event)
            .iter()
            .filter(|input| letters.holds(&input.id))
        {
            latest.insert(
                input.id.clone(),
                (input.text.clone(), input.checklist_spans.clone()),
            );
        }
    }
    latest
}

pub(crate) fn input_rows(event: &LogEvent) -> &[LoggedInput] {
    match event {
        LogEvent::TurnStarted { inputs, .. }
        | LogEvent::InputRevised { inputs, .. }
        | LogEvent::InputCommitted { inputs, .. } => inputs,
        _ => &[],
    }
}

pub(crate) fn apply_latest_mail(event: &mut AgentEvent, latest: &LatestMail) {
    if let AgentEvent::InputAccepted {
        id,
        text,
        checklist_spans,
        ..
    } = event
        && let Some((latest_text, latest_spans)) = latest.get(id)
    {
        text.clone_from(latest_text);
        checklist_spans.clone_from(latest_spans);
    }
}

pub(crate) fn input_rewrite(event: &LogEvent) -> Option<&InputId> {
    match event {
        LogEvent::HookApplied {
            point,
            input_id: Some(id),
            change: HookChange::Text { .. },
            ..
        } if point == crate::plugin::hooks::points::USER_INPUT => Some(id),
        _ => None,
    }
}

pub(crate) fn committed_inputs(inputs: &[LoggedInput]) -> impl Iterator<Item = &LoggedInput> {
    inputs
        .iter()
        .filter(|input| !crate::agent::retry::is_call_note_id(&input.id))
}

pub(crate) fn visit_delivered_ids(event: &LogEvent, mut visit: impl FnMut(&InputId)) {
    match event {
        LogEvent::TurnStarted { inputs, .. } if inputs.is_empty() => {
            if let Some(id) = super::single_opening_id(event) {
                visit(&id);
            }
        }
        LogEvent::TurnStarted { inputs, .. } => {
            inputs.iter().map(|input| &input.id).for_each(visit)
        }
        LogEvent::InputDelivered { ids, .. } => ids.iter().for_each(visit),
        LogEvent::InputCommitted { inputs, .. } => committed_inputs(inputs)
            .map(|input| &input.id)
            .for_each(visit),
        _ => {}
    }
}

#[derive(Default)]
struct Inputs {
    known: BTreeMap<InputId, (DeliveryMode, LoggedInput)>,
    mail: BTreeMap<InputId, wisp_protocol::MailFrom>,
    delivered: BTreeSet<InputId>,
    last_attempt: BTreeMap<(u64, u32), u32>,
}

impl Inputs {
    fn read(records: &[LogRecord]) -> Inputs {
        let mut inputs = Inputs::default();
        for record in records {
            visit_delivered_ids(&record.event, |id| {
                inputs.delivered.insert(id.clone());
            });
            match &record.event {
                event @ LogEvent::TurnStarted { .. } => {
                    for input in opening_of(event) {
                        inputs
                            .known
                            .entry(input.id.clone())
                            .or_insert((DeliveryMode::Queue, input));
                    }
                }
                LogEvent::InputAccepted {
                    id,
                    mode,
                    text,
                    images,
                    from,
                    checklist_spans,
                    ..
                } => {
                    let input = LoggedInput {
                        id: id.clone(),
                        text: text.clone(),
                        images: images.clone(),
                        note: None,
                        checklist_spans: checklist_spans.clone(),
                    };
                    inputs.known.insert(id.clone(), (*mode, input));
                    if let Some(from) = from {
                        inputs.mail.insert(id.clone(), from.clone());
                    }
                }
                LogEvent::InputCommitted { inputs: list, .. } => {
                    for input in committed_inputs(list) {
                        inputs
                            .known
                            .entry(input.id.clone())
                            .or_insert((DeliveryMode::Steer, input.clone()));
                    }
                }
                LogEvent::SearchStarted {
                    turn,
                    step,
                    attempt,
                    ..
                }
                | LogEvent::Citations {
                    turn,
                    step,
                    attempt,
                    ..
                } => inputs.attempt(*turn, *step, *attempt),
                LogEvent::SearchEnded {
                    turn: Some(turn),
                    step,
                    attempt,
                    ..
                } => inputs.attempt(*turn, *step, *attempt),
                _ => {}
            }
        }
        inputs
    }

    fn attempt(&mut self, turn: u64, step: u32, attempt: u32) {
        let last = self.last_attempt.entry((turn, step)).or_insert(attempt);
        *last = (*last).max(attempt);
    }

    fn last(&self, turn: u64, step: u32, attempt: u32) -> bool {
        self.last_attempt
            .get(&(turn, step))
            .is_none_or(|last| *last == attempt)
    }
}

struct Replay<'a> {
    inputs: Inputs,
    latest_mail: &'a LatestMail,
    offer: Option<(u64, RetryOffer)>,
    out: Vec<AgentEvent>,
    turn: u64,
    step: u32,
    replied: bool,
    accepted: BTreeSet<InputId>,
    delivered: BTreeSet<InputId>,
    step_end: Option<AgentEvent>,
    citations: Vec<AgentEvent>,
    model: &'a str,
    turn_model: Option<&'a str>,
    records: &'a [LogRecord],
    toolbox: &'a Toolbox,
    todos: Vec<TodoItem>,
    home: Option<&'a Path>,
    redactions: Redactions,
    confirmed_prepared: BTreeSet<usize>,
    placed: PlacedPlan,
    compaction_failures: BTreeMap<u64, Vec<(ErrorKind, &'a str)>>,
}

impl<'a> Replay<'a> {
    fn flush_end(&mut self) {
        self.out.extend(self.step_end.take());
    }

    fn enter_step(&mut self, step: u32) {
        if step <= self.step {
            return;
        }
        self.flush_end();
        self.out.push(AgentEvent::StepStarted { step });
        self.step = step;
        self.replied = false;
    }

    fn accept(&mut self, id: &InputId) {
        if !self.accepted.insert(id.clone()) {
            return;
        }
        if let Some((mode, input)) = self.inputs.known.get(id) {
            let mut event = AgentEvent::InputAccepted {
                opening: false,
                id: input.id.clone(),
                mode: *mode,
                text: input.text.clone(),
                checklist_spans: input.checklist_spans.clone(),
                images: input.images.clone(),
                replaces: None,
                held: false,
                front: false,
                from: self.inputs.mail.get(id).cloned(),
            };
            apply_latest_mail(&mut event, self.latest_mail);
            if let AgentEvent::InputAccepted {
                text,
                checklist_spans,
                ..
            } = &mut event
            {
                scrub_shown(text, checklist_spans, self.home, &self.redactions);
            }
            self.out.push(event);
        }
    }

    fn deliver(&mut self, ids: &[InputId], step: u32) {
        let fresh: Vec<InputId> = ids
            .iter()
            .filter(|id| !self.delivered.contains(*id))
            .cloned()
            .collect();
        if fresh.is_empty() {
            return;
        }
        for id in &fresh {
            self.accept(id);
            self.delivered.insert(id.clone());
        }
        self.out
            .push(AgentEvent::InputDelivered { ids: fresh, step });
    }

    fn emit_reply_block(
        &mut self,
        index: usize,
        block: &ContentBlock,
        beside: Option<&ContentBlock>,
    ) {
        let (kind, body) = match block {
            ContentBlock::Text { text } => (BlockKind::Text, Some(text.clone())),
            ContentBlock::Thinking { thinking, .. } => {
                (BlockKind::Thinking, Some(thinking.clone()))
            }
            ContentBlock::RedactedThinking { .. } => (BlockKind::RedactedThinking, None),
            ContentBlock::Opaque { raw, .. }
                if raw.get("type").and_then(Value::as_str) == Some("text") =>
            {
                let text = raw.get("text").and_then(Value::as_str).unwrap_or_default();
                (BlockKind::Text, Some(text.to_owned()))
            }
            _ => return,
        };
        let mut deltas = match (body, &kind) {
            (Some(text), BlockKind::Thinking) => {
                vec![AgentEvent::ThinkingDelta { index, text }]
            }
            (Some(text), _) => self.cited_spans(index, text, beside),
            (None, _) => Vec::new(),
        };
        for delta in &mut deltas {
            if let AgentEvent::TextDelta { text, .. } | AgentEvent::ThinkingDelta { text, .. } =
                delta
            {
                crate::tool::scrub_held_values_in_place(text, &self.redactions);
            }
        }
        self.out.push(AgentEvent::BlockStarted { index, kind });
        self.out.extend(deltas);
        self.out.push(AgentEvent::BlockStopped { index });
    }

    fn start_reply(&mut self, floor: u32) {
        let next = self
            .step
            .saturating_add(u32::from(self.step == 0 || self.replied));
        self.enter_step(floor.max(next));
        self.replied = true;
    }

    fn reply(&mut self, message: &LoggedMessage) {
        self.start_reply(0);
        if quiet_end(message.content.iter().filter_map(LoggedBlock::as_inline)) {
            return;
        }
        let indices = forms::stream_indices(&message.content);
        let mut envelope = None;
        for (position, block) in message.content.iter().enumerate() {
            let LoggedBlock::Inline(block) = block else {
                continue;
            };
            let index = indices.as_ref().and_then(|i| i.get(position).copied());
            let index = index.unwrap_or(position);
            let beside = envelope.replace(block);
            self.emit_reply_block(index, block, beside);
        }
        self.out.append(&mut self.citations);
    }

    fn emit_placed(&mut self, commit: usize, range: Range<usize>) {
        let records = self.records;
        let Some(LogEvent::MessageCommitted {
            message,
            positions: Some(pos),
            ..
        }) = records.get(commit).map(|r| &r.event)
        else {
            return;
        };
        if range.start == 0 {
            self.start_reply(pos.step);
        }
        self.flush_end();
        for position in range {
            if let (Some(&index), Some(LoggedBlock::Inline(block))) =
                (pos.blocks.get(position), message.content.get(position))
            {
                self.emit_reply_block(index, block, None);
            }
        }
    }

    fn cited_spans(
        &mut self,
        index: usize,
        text: String,
        envelope: Option<&ContentBlock>,
    ) -> Vec<AgentEvent> {
        let delta = |text: &str| AgentEvent::TextDelta {
            index,
            text: text.to_owned(),
        };
        let mut out = Vec::new();
        let mut from = 0;
        for (end, url) in envelope.map(forms::cited_ends).unwrap_or_default() {
            let Some(piece) = text.get(from..end) else {
                continue;
            };
            let Some(cited) = self.take_source(index, &url) else {
                continue;
            };
            out.extend((!piece.is_empty()).then(|| delta(piece)));
            out.push(cited);
            from = end;
        }
        let rest = text.get(from..).unwrap_or_default();
        out.extend((from == 0 || !rest.is_empty()).then(|| delta(rest)));
        out
    }

    fn take_source(&mut self, at: usize, url: &str) -> Option<AgentEvent> {
        let (step, attempt, source) = self.citations.iter_mut().find_map(|event| match event {
            AgentEvent::Citations {
                index,
                sources,
                step,
                attempt,
            } if *index == at => {
                let found = sources.iter().position(|s| s.url == url)?;
                Some((*step, *attempt, sources.remove(found)))
            }
            _ => None,
        })?;
        self.citations
            .retain(|e| !matches!(e, AgentEvent::Citations { sources, .. } if sources.is_empty()));
        let sources = vec![source];
        Some(AgentEvent::Citations {
            step,
            attempt,
            index: at,
            sources,
        })
    }

    fn ended(&mut self, turn: u64, mut outcome: TurnOutcome, stats: wisp_protocol::TurnStats) {
        self.flush_end();
        self.citations.clear();
        let compaction_failures = self.compaction_failures.remove(&turn);
        if let TurnOutcome::Error {
            kind,
            offer,
            message,
            ..
        } = &mut outcome
        {
            if message != REDACTED
                && compaction_failures.is_some_and(|failures| {
                    failures.into_iter().any(|(error, earlier)| {
                        error == *kind && same_compaction_reason(earlier, message)
                    })
                })
            {
                *message = compaction_terminal_message(std::mem::take(message));
            }
            *offer = self
                .offer
                .as_ref()
                .filter(|(on, _)| *on == turn)
                .map(|(_, offer)| offer.clone());
        }
        self.out.push(AgentEvent::TurnEnded { outcome, stats });
    }

    fn rebuild_todos(&mut self, through: usize) {
        let records = self.records.get(..=through).unwrap_or(self.records);
        self.show_todos(None, wisp_protocol::todos::checklist(records));
    }

    fn show_todos(&mut self, call_id: Option<String>, mut items: Vec<TodoItem>) {
        scrub_todos(&mut items, self.home, &self.redactions);
        if call_id.is_some() || items != self.todos {
            self.todos.clone_from(&items);
            self.out.push(AgentEvent::TodosUpdated { call_id, items });
        }
    }

    fn event(&mut self, record_index: usize, schema_version: u16, event: &'a LogEvent, seed: bool) {
        let shown = match model_row(event) {
            ModelRow::Restatement => return,
            ModelRow::Settings(model, shown) => {
                self.model = model;
                shown
            }
            ModelRow::Turn(model) => {
                self.turn_model = model;
                false
            }
            ModelRow::Other => false,
        };
        if seed
            && !matches!(
                event,
                LogEvent::InputAccepted { .. } | LogEvent::AgentRenamed { .. }
            )
            && feature_state(event).is_none()
            && input_rewrite(event).is_none()
        {
            return;
        }
        if let LogEvent::CompactionFailed {
            turn: Some(turn),
            kind,
            message,
            ..
        } = event
            && let Some(kind) = hook_compaction_error_kind(kind)
        {
            self.compaction_failures
                .entry(*turn)
                .or_default()
                .push((kind, message));
        }
        match event {
            LogEvent::TurnStarted {
                turn,
                origin,
                retry_of,
                ends,
                ..
            } => {
                self.flush_end();
                self.citations.clear();
                self.turn = *turn;
                self.step = 0;
                self.replied = false;
                self.delivered.clear();
                self.out.push(AgentEvent::TurnStarted {
                    turn: *turn,
                    origin: *origin,
                    retry_of: *retry_of,
                    answers: None,
                    ends: ends.clone(),
                });
                self.enter_step(1);
                let mut ids = Vec::new();
                visit_delivered_ids(event, |id| ids.push(id.clone()));
                self.deliver(&ids, 1);
            }
            LogEvent::InputAccepted { id, .. } if self.inputs.delivered.contains(id) => {
                self.accept(id);
            }
            LogEvent::InputDelivered { step, ids, .. } => {
                self.enter_step(*step);
                self.deliver(ids, *step);
            }
            LogEvent::InputCommitted { step, inputs, .. } => {
                let ids: Vec<InputId> = committed_inputs(inputs).map(|i| i.id.clone()).collect();
                self.deliver(&ids, *step);
            }
            LogEvent::InputWithdrawn { ids, by, .. } => {
                let ids: Vec<InputId> = ids
                    .iter()
                    .filter(|id| self.delivered.contains(*id))
                    .cloned()
                    .collect();
                if !ids.is_empty() {
                    self.out.push(AgentEvent::InputWithdrawn {
                        ids,
                        by: by.clone(),
                    });
                }
            }
            LogEvent::StepEnded {
                step,
                usage,
                cost_usd,
                lower_bound,
                ..
            } => {
                self.enter_step(*step);
                self.step_end = Some(AgentEvent::StepEnded {
                    step: *step,
                    usage: *usage,
                    cost_usd: *cost_usd,
                    lower_bound: *lower_bound,
                });
            }
            LogEvent::SearchStarted {
                turn,
                step,
                attempt,
                ..
            } if self.inputs.last(*turn, *step, *attempt) => {
                self.enter_step(*step);
                self.out.extend(live_event(event));
            }
            LogEvent::SearchEnded {
                turn,
                step,
                attempt,
                ..
            } if self.inputs.last(turn.unwrap_or(self.turn), *step, *attempt) => {
                self.out.extend(live_event(event));
            }
            LogEvent::Citations {
                turn,
                step,
                attempt,
                ..
            } if self.inputs.last(*turn, *step, *attempt) => {
                self.citations.extend(live_event(event));
            }
            LogEvent::MessageCommitted { message, .. } if message.role == Role::Assistant => {
                if let Some(range) = self.placed.at_commit.get(&record_index).cloned() {
                    self.emit_placed(record_index, range);
                    self.out.append(&mut self.citations);
                } else {
                    self.reply(message);
                }
            }
            LogEvent::ContextCompacted {
                turn,
                trigger,
                engine,
                before,
                after,
                partial,
                usage,
                summary,
                block,
                requested_by,
                ..
            } => {
                self.flush_end();
                if requested_by.is_some() {
                    self.out.push(AgentEvent::CompactionStarted {
                        trigger: *trigger,
                        turn: *turn,
                        switch: None,
                        requested_by: requested_by.clone(),
                    });
                }
                let summary = summary.clone().or_else(|| {
                    block
                        .as_ref()
                        .and_then(|b| b.get("content"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                self.out.push(AgentEvent::Compacted {
                    trigger: *trigger,
                    engine: *engine,
                    before: *before,
                    after: *after,
                    partial: *partial,
                    converted: *trigger == wisp_protocol::CompactionTrigger::Convert,
                    summary,
                    paused: false,
                    cache_effect: CacheEffect::Rebuilt {
                        reason: RebuildReason::Compaction,
                    },
                    usage: *usage,
                    cost: None,
                    answers: None,
                    turn: *turn,
                });
            }
            LogEvent::CompactionFailed {
                turn,
                trigger,
                engine,
                kind,
                message,
                usage,
                requested_by: requested_by @ Some(_),
                ..
            } => {
                self.flush_end();
                self.out.push(AgentEvent::CompactionStarted {
                    trigger: *trigger,
                    turn: *turn,
                    switch: None,
                    requested_by: requested_by.clone(),
                });
                self.out.push(AgentEvent::CompactionFailed {
                    trigger: *trigger,
                    engine: *engine,
                    kind: kind.clone(),
                    message: message.clone(),
                    usage: *usage,
                    cost: None,
                    answers: None,
                    turn: *turn,
                    paused: false,
                    requested_by: requested_by.clone(),
                });
            }
            LogEvent::CacheMiss { .. }
            | LogEvent::CacheMissRepeated { .. }
            | LogEvent::Fallback { .. }
            | LogEvent::WindowLowered { .. } => self.out.extend(live_event(event)),
            LogEvent::Retrying {
                turn: Some(_),
                attempt,
                delay_ms,
                reason,
                step,
                kind,
                detail,
                usage,
                partial_output,
                model,
                cost_usd,
                lower_bound,
                resend,
                busy,
                ..
            } => {
                let step = step.unwrap_or(self.step);
                self.enter_step(step);
                let chars = partial_output.as_deref().map_or(0, |p| p.chars().count());
                self.out.push(AgentEvent::Retrying {
                    attempt: *attempt,
                    delay_ms: *delay_ms,
                    reason: reason.clone(),
                    step,
                    kind: kind.unwrap_or(ErrorKind::Other),
                    detail: detail.clone(),
                    max_attempts: 0,
                    discarded_blocks: 0,
                    discarded_chars: u64::try_from(chars).unwrap_or(u64::MAX),
                    usage: *usage,
                    model: model.clone(),
                    cost_usd: *cost_usd,
                    lower_bound: *lower_bound,
                    resend: *resend,
                    busy: *busy,
                });
            }
            LogEvent::SettingsChanged {
                model,
                effort,
                cache,
                endpoint_name,
                account_bound,
                turn,
                ..
            } if shown => self.out.push(AgentEvent::SettingsChanged {
                answers: None,
                endpoint: endpoint_name.clone().unwrap_or_default(),
                model: model.clone(),
                effort: *effort,
                cache: cache.clone(),
                account_bound: account_bound.clone(),
                changes: Vec::new(),
                withdrawn: None,
                restored: None,
                turn: *turn,
            }),
            event if let Some(fact) = feature_state(event) => match fact {
                FeatureFact::Pair {
                    feature,
                    endpoint: Some(endpoint),
                    model,
                    state,
                } => self.out.push(state_event(feature, endpoint, model, state)),
                FeatureFact::Pair { endpoint: None, .. } => {}
                FeatureFact::Search { endpoint, state } => {
                    let model = self.turn_model.unwrap_or(self.model);
                    let event = state_event(Feature::NativeWebSearch, endpoint, model, state);
                    self.out.push(event);
                }
            },
            LogEvent::PluginsChanged {
                added,
                updated,
                removed,
                kept,
                notes,
                ..
            } => self.out.push(AgentEvent::PluginsChanged {
                added: added.clone(),
                updated: updated.clone(),
                removed: removed.clone(),
                kept: kept.clone(),
                notes: notes.clone(),
                links: None,
            }),
            LogEvent::ToolsChanged {
                via,
                added,
                removed,
                copy,
                ..
            } => self.out.push(AgentEvent::ToolsChanged {
                added: added.clone(),
                removed: removed.clone(),
                via: *via,
                cache: copy.system_prompt.is_some().then_some(
                    wisp_protocol::CacheEffect::Rebuilt {
                        reason: wisp_protocol::RebuildReason::ToolsChange,
                    },
                ),
            }),
            LogEvent::TurnEnded {
                turn,
                outcome,
                stats,
                ..
            } => self.ended(*turn, outcome.clone(), stats.clone()),
            LogEvent::Rewound {
                point,
                reason,
                dropped,
                cache,
                ..
            } => {
                self.flush_end();
                self.out.push(AgentEvent::Rewound {
                    answers: None,
                    point: *point,
                    reason: reason.clone(),
                    dropped: dropped.clone(),
                    returned: Vec::new(),
                    cache: cache.clone(),
                });
                self.rebuild_todos(record_index);
            }
            LogEvent::TodosUpdated { call_id, items, .. } => {
                self.flush_end();
                self.show_todos(Some(call_id.clone()), items.clone());
            }
            LogEvent::AgentRenamed { agent, to, .. } => {
                self.flush_end();
                self.out.push(AgentEvent::AgentRenamed {
                    request: None,
                    agent: agent.clone(),
                    to: to.clone(),
                });
            }
            LogEvent::HookRan { .. } | LogEvent::HookApplied { .. } => {
                self.flush_end();
                self.out.extend(live_event(event));
            }
            LogEvent::ToolCallRequested { .. }
            | LogEvent::ToolCallStarted { .. }
            | LogEvent::ToolCallFinished { .. }
            | LogEvent::QuestionAsked { .. }
            | LogEvent::QuestionClosed { .. } => {
                if let Some((_, mut replayed)) = replayed(event) {
                    if let AgentEvent::ToolCallRequested { tool, display, .. } = &mut replayed
                        && let Some(declared) = self.toolbox.get(tool)
                    {
                        display.purpose = declared.meta().purpose;
                    }
                    scrub_replayed_tool_call(
                        &mut replayed,
                        record_index,
                        schema_version,
                        &self.confirmed_prepared,
                        self.home,
                        &self.redactions,
                    );
                    if let Some((commit, range)) = self.placed.before.get(&record_index).cloned() {
                        self.emit_placed(commit, range);
                    }
                    self.flush_end();
                    self.out.push(replayed);
                }
            }
            LogEvent::SessionStarted { .. }
            | LogEvent::InputAccepted { .. }
            | LogEvent::InputRevised { .. }
            | LogEvent::InputHeld { .. }
            | LogEvent::InputUnheld { .. }
            | LogEvent::Retrying { .. }
            | LogEvent::RebuildMarked { .. }
            | LogEvent::AttachmentsWithdrawn { .. }
            | LogEvent::CacheRefresh { .. }
            | LogEvent::ModelAsked { .. }
            | LogEvent::SessionNamed { .. }
            | LogEvent::VoiceCall { .. }
            | LogEvent::UnknownProviderEvent { .. }
            | LogEvent::InputTransformations { .. }
            | LogEvent::Rejected { .. }
            | LogEvent::WakeHeld { .. }
            | LogEvent::AgentRefused { .. }
            | LogEvent::SecretSeen { .. }
            | LogEvent::AgentSpawned { .. }
            | LogEvent::AgentEnded { .. }
            | LogEvent::AgentReported { .. }
            | LogEvent::MessageCommitted { .. }
            | LogEvent::ReturnedTaken { .. }
            | LogEvent::SessionEnded { .. }
            | LogEvent::ImageLost { .. }
            | LogEvent::ResumeFellBack { .. }
            | LogEvent::SessionResumed { .. }
            | LogEvent::SettingsChanged { .. }
            | LogEvent::PerMessageEffort { .. }
            | LogEvent::BindingControls { .. }
            | LogEvent::NativeWebSearch { .. }
            | LogEvent::NativeCompaction { .. }
            | LogEvent::InlineTools { .. }
            | LogEvent::DeferredTools { .. }
            | LogEvent::CompactionPrepared { .. }
            | LogEvent::CompactionFailed { .. }
            | LogEvent::TailClosed { .. }
            | LogEvent::RenderingForm { .. }
            | LogEvent::ThinkingCut { .. }
            | LogEvent::SearchHistoryRendered { .. }
            | LogEvent::AttachmentsAsNotes { .. }
            | LogEvent::SearchHistoryUnreadable { .. }
            | LogEvent::SystemMarkerDropped { .. }
            | LogEvent::WebSearchNotRun { .. }
            | LogEvent::SearchStarted { .. }
            | LogEvent::SearchEnded { .. }
            | LogEvent::Citations { .. }
            | LogEvent::InstructionsLoaded { .. }
            | LogEvent::InstructionsChanged { .. }
            | LogEvent::ProcessStarted { .. }
            | LogEvent::ProcessEnded { .. }
            | LogEvent::ProcessResized { .. }
            | LogEvent::ProcessAttached { .. }
            | LogEvent::ProcessDetached { .. }
            | LogEvent::ProcessHeard { .. }
            | LogEvent::ProcessNeedsInput { .. }
            | LogEvent::ProcessNeedsInputCleared { .. }
            | LogEvent::ProcessBoxOpened(_)
            | LogEvent::ProcessBoxWithdrawn { .. }
            | LogEvent::EndpointSaved { .. }
            | LogEvent::EndpointNotSaved { .. }
            | LogEvent::EndpointEdited { .. }
            | LogEvent::EndpointRemoved { .. }
            | LogEvent::EndpointsChanged { .. }
            | LogEvent::AcpUnknown(_)
            | LogEvent::AcpSession { .. }
            | LogEvent::AcpPermission { .. }
            | LogEvent::Unknown => {}
        }
    }

    fn run(mut self, first: usize, run: Option<u64>) -> Vec<AgentEvent> {
        let records = self.records;
        for (index, record) in records.iter().enumerate() {
            let seed = index < first;
            if seed
                && run.is_some_and(|run| record.seq < run)
                && matches!(record.event, LogEvent::InputAccepted { .. })
            {
                continue;
            }
            if !seed && matches!(record.event, LogEvent::SessionResumed { .. }) {
                self.flush_end();
                self.inputs = Inputs::read(run_of(records, index));
                self.accepted.clear();
                self.delivered.clear();
                self.compaction_failures.clear();
                self.out.push(AgentEvent::SessionResumed {
                    turns: self.turn,
                    moved: Vec::new(),
                    stay: Vec::new(),
                });
            }
            self.event(index, record.schema_version, &record.event, seed);
        }
        self.flush_end();
        if !self.todos.is_empty() && self.toolbox.provider_of(crate::tool::TODOS).is_none() {
            self.out.push(AgentEvent::TodosUpdated {
                call_id: None,
                items: Vec::new(),
            });
        }
        for event in &mut self.out {
            if let Some(audit) = crate::session::agent_hook_audit(event) {
                audit.scrub(self.home, &self.redactions);
            }
        }
        self.out
    }
}

fn same_compaction_reason(earlier: &str, terminal: &str) -> bool {
    let Some((prefix, tail)) = terminal.split_once(REDACTED) else {
        return earlier == terminal;
    };
    let (middle, suffix) = tail
        .rsplit_once(REDACTED)
        .map_or((None, tail), |(middle, suffix)| (Some(middle), suffix));
    let Some(mut available) = earlier
        .strip_prefix(prefix)
        .and_then(|earlier| earlier.strip_suffix(suffix))
    else {
        return false;
    };
    for literal in middle.into_iter().flat_map(|middle| middle.split(REDACTED)) {
        let Some((_, rest)) = available.split_once(literal) else {
            return false;
        };
        available = rest;
    }
    true
}

pub(crate) enum ModelRow<'a> {
    Restatement,
    Settings(&'a str, bool),
    Turn(Option<&'a str>),
    Other,
}

pub(crate) fn model_row(event: &LogEvent) -> ModelRow<'_> {
    match event {
        LogEvent::SessionStarted { model, .. } => ModelRow::Settings(model, true),
        LogEvent::SettingsChanged {
            model,
            withdrawn,
            changes,
            ..
        } => {
            if withdrawn.is_none() && only_flag_restatements(changes) {
                ModelRow::Restatement
            } else {
                ModelRow::Settings(model, withdrawn.is_none() && !only_client_owned(changes))
            }
        }
        LogEvent::TurnStarted { model, .. } => ModelRow::Turn(model.as_deref()),
        _ => ModelRow::Other,
    }
}

fn only_client_owned(changes: &[LoggedChange]) -> bool {
    let mut known = changes.iter().filter_map(|c| c.target.known()).peekable();
    known.peek().is_some() && known.all(|t| t.spec().owner == Owner::Client)
}

fn only_flag_restatements(changes: &[LoggedChange]) -> bool {
    !changes.is_empty()
        && changes.iter().all(|change| {
            matches!(change.target.known(), Some(SettingTarget::Name(_)))
                && change.layer == Layer::Flag
                && change.when == When::NextTurn
                && change.saved.is_none()
        })
}

fn run_of(records: &[LogRecord], start: usize) -> &[LogRecord] {
    let rest = records.get(start..).unwrap_or_default();
    let end = rest
        .iter()
        .skip(1)
        .position(|r| matches!(r.event, LogEvent::SessionResumed { .. }))
        .map_or(rest.len(), |p| p + 1);
    rest.get(..end).unwrap_or_default()
}

struct OpenCall {
    pending: usize,
    unique: Option<usize>,
}

fn outcome_confirms_prepared(outcome: &wisp_protocol::ToolOutcome) -> bool {
    matches!(
        outcome,
        wisp_protocol::ToolOutcome::Completed { .. }
            | wisp_protocol::ToolOutcome::TimedOut { .. }
            | wisp_protocol::ToolOutcome::Cancelled
            | wisp_protocol::ToolOutcome::Failed { .. }
            | wisp_protocol::ToolOutcome::Backgrounded { .. }
    )
}

fn is_turn_boundary(event: &LogEvent) -> bool {
    matches!(
        event,
        LogEvent::SessionResumed { .. }
            | LogEvent::SessionEnded { .. }
            | LogEvent::TurnStarted { .. }
            | LogEvent::TurnEnded { .. }
            | LogEvent::Rewound { .. }
    )
}

#[derive(Default)]
struct PlacedPlan {
    before: BTreeMap<usize, (usize, Range<usize>)>,
    at_commit: BTreeMap<usize, Range<usize>>,
}

#[derive(Default)]
struct StepScan {
    cards: Vec<(usize, usize)>,
    commit: Option<usize>,
    ambiguous: bool,
    step_end: Option<usize>,
}

fn placed_commit(records: &[LogRecord], index: usize) -> Option<&[usize]> {
    let LogEvent::MessageCommitted {
        message,
        positions: Some(positions),
        ..
    } = &records.get(index)?.event
    else {
        return None;
    };
    let text_only = message.content.iter().all(|block| {
        matches!(block, LoggedBlock::Inline(ContentBlock::Text { text }) if !text.is_empty())
    });
    let valid = message.role == Role::Assistant
        && !message.content.is_empty()
        && !quiet_end(message.content.iter().filter_map(LoggedBlock::as_inline))
        && text_only
        && positions.blocks.len() == message.content.len()
        && positions.blocks.windows(2).all(|w| w[0] < w[1]);
    valid.then_some(positions.blocks.as_slice())
}

fn finalize_occurrence(
    records: &[LogRecord],
    first: usize,
    open: &mut BTreeMap<(u64, u32), StepScan>,
    plan: &mut PlacedPlan,
) {
    for scan in std::mem::take(open).into_values() {
        let Some(commit) = scan.commit.filter(|&c| {
            !scan.ambiguous
                && c >= first
                && !scan.cards.is_empty()
                && scan.step_end.is_some_and(|end| c < end)
        }) else {
            continue;
        };
        let Some(blocks) = placed_commit(records, commit) else {
            continue;
        };
        let cards_ok = scan.cards.iter().all(|&(idx, block)| {
            idx >= first && idx < commit && blocks.binary_search(&block).is_err()
        }) && scan.cards.windows(2).all(|w| w[0].1 < w[1].1);
        if !cards_ok {
            continue;
        }
        let mut cursor = 0;
        for &(req_idx, card_block) in &scan.cards {
            let next = blocks.partition_point(|&b| b < card_block);
            if next > cursor {
                plan.before.insert(req_idx, (commit, cursor..next));
                cursor = next;
            }
        }
        plan.at_commit.insert(commit, cursor..blocks.len());
    }
}

fn placed_plan(records: &[LogRecord], first: usize) -> PlacedPlan {
    let (mut plan, mut open) = (
        PlacedPlan::default(),
        BTreeMap::<(u64, u32), StepScan>::new(),
    );
    for (index, record) in records.iter().enumerate() {
        match &record.event {
            e if is_turn_boundary(e) => finalize_occurrence(records, first, &mut open, &mut plan),
            LogEvent::ToolCallRequested {
                turn, step, block, ..
            } => {
                open.entry((*turn, *step))
                    .or_default()
                    .cards
                    .push((index, *block));
            }
            LogEvent::MessageCommitted {
                turn,
                positions: Some(pos),
                ..
            } => {
                let entry = open.entry((*turn, pos.step)).or_default();
                entry.ambiguous |= entry.commit.replace(index).is_some();
            }
            LogEvent::StepEnded { turn, step, .. } => {
                open.entry((*turn, *step))
                    .or_default()
                    .step_end
                    .get_or_insert(index);
            }
            _ => {}
        }
    }
    finalize_occurrence(records, first, &mut open, &mut plan);
    plan
}

pub(crate) fn confirmed_prepared_calls(records: &[LogRecord]) -> BTreeSet<usize> {
    let mut open: BTreeMap<(u64, String), OpenCall> = BTreeMap::new();
    let mut confirmed = BTreeSet::new();
    for (index, record) in records.iter().enumerate() {
        match &record.event {
            event if is_turn_boundary(event) => {
                open.clear();
            }
            LogEvent::ToolCallRequested {
                turn,
                call_id,
                refused,
                ..
            } => {
                let key = (*turn, call_id.clone());
                match open.get_mut(&key) {
                    None => {
                        open.insert(
                            key,
                            OpenCall {
                                pending: 1,
                                unique: (!*refused).then_some(index),
                            },
                        );
                    }
                    Some(entry) => {
                        entry.pending += 1;
                        if let Some(prev) = entry.unique.take() {
                            confirmed.remove(&prev);
                        }
                    }
                }
            }
            LogEvent::ToolCallStarted { turn, call_id, .. } => {
                if let Some(entry) = open.get(&(*turn, call_id.clone()))
                    && entry.pending == 1
                    && let Some(idx) = entry.unique
                {
                    confirmed.insert(idx);
                }
            }
            LogEvent::ToolCallFinished {
                turn,
                call_id,
                outcome,
                ..
            } => {
                let key = (*turn, call_id.clone());
                if let Some(entry) = open.get_mut(&key) {
                    if entry.pending == 1
                        && outcome_confirms_prepared(outcome)
                        && let Some(idx) = entry.unique
                    {
                        confirmed.insert(idx);
                    }
                    entry.pending -= 1;
                    if entry.pending == 0 {
                        open.remove(&key);
                    }
                }
            }
            _ => {}
        }
    }
    confirmed
}

pub(crate) fn scrub_replayed_tool_call(
    event: &mut AgentEvent,
    record_index: usize,
    schema_version: u16,
    confirmed_prepared: &BTreeSet<usize>,
    home: Option<&Path>,
    held: &Redactions,
) {
    if let AgentEvent::ToolCallRequested {
        tool,
        input,
        display,
        refused,
        ..
    } = event
    {
        if schema_version < wisp_protocol::log::TOOL_REFUSAL_SINCE
            && !confirmed_prepared.contains(&record_index)
        {
            *refused = true;
        }
        crate::tool::scrub_tool_call(tool, input, display, home, held, *refused);
    }
    if let AgentEvent::ToolCallFinished { output, result, .. } = event {
        for text in std::iter::once(&mut output.tail).chain(result.iter_mut()) {
            crate::tool::scrub_held_in_place(text, held);
        }
    }
}

pub fn transcript(
    records: &[LogRecord],
    toolbox: &Toolbox,
    offer: Option<(u64, RetryOffer)>,
) -> Vec<AgentEvent> {
    super::transcript_with_home(records, toolbox, offer, os_detection_home().as_deref())
}

pub(crate) fn transcript_with_home(
    records: &[LogRecord],
    toolbox: &Toolbox,
    offer: Option<(u64, RetryOffer)>,
    home: Option<&Path>,
) -> Vec<AgentEvent> {
    let latest = latest_mail(records);
    transcript_with_latest(records, &latest, toolbox, offer, home, 0, None)
}

pub(crate) fn transcript_with_latest(
    records: &[LogRecord],
    latest: &LatestMail,
    toolbox: &Toolbox,
    offer: Option<(u64, RetryOffer)>,
    home: Option<&Path>,
    first: usize,
    tail: Option<&Tail>,
) -> Vec<AgentEvent> {
    let run = tail.and_then(|tail| tail.run);
    Replay {
        inputs: Inputs::read(run_of(
            records,
            run.map_or(0, |seq| records.partition_point(|r| r.seq < seq)),
        )),
        latest_mail: latest,
        offer,
        out: Vec::new(),
        turn: tail.map_or(0, |tail| tail.before),
        step: 0,
        replied: false,
        accepted: BTreeSet::new(),
        delivered: BTreeSet::new(),
        step_end: None,
        citations: Vec::new(),
        model: "",
        turn_model: None,
        records,
        toolbox,
        todos: Vec::new(),
        home,
        redactions: held(),
        confirmed_prepared: confirmed_prepared_calls(records),
        placed: placed_plan(records, first),
        compaction_failures: BTreeMap::new(),
    }
    .run(first, run)
}

#[cfg(test)]
mod tests;
