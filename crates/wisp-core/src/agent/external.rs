use std::collections::BTreeMap;
use std::pin::Pin;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::mpsc;
use wisp_protocol::log::{LogEvent, UnknownKind};
use wisp_protocol::{
    AgentEvent, ClientCommand, ContentBlock, ErrorKind, InputId, Message, OutputKind, Role,
    StopReason, TodoItem, TodoStatus, ToolAction, ToolDisplay, ToolOutcome, ToolPurpose,
    TurnOutcome,
};

use super::{
    Agent, Captured, Durability, LiveTail, LogWrite, Pending, emit, mask_live, millis, naming,
    output_view, todo_provenance, translate, withdraw,
};
use crate::acp::{self, AcpError, Control, Link, wire};
use crate::provider::{Assembler, Delta, MODEL_CANT_TAKE, ProviderEvent};

const ACP_STEP_TOOL: &str = "acp_step";

pub(super) struct Acp {
    link: Link,
    events: mpsc::UnboundedReceiver<acp::Event>,
}

enum Wait<T> {
    Done(T, Option<AcpError>),
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    Text,
    Thinking,
}

struct Card {
    call_id: String,
    opened: Instant,
    finished: bool,
}

#[derive(Default)]
struct LiveStream {
    asm: Assembler,
    tails: BTreeMap<usize, LiveTail>,
    open: Option<(usize, ChunkKind)>,
    next_index: usize,
    cards: BTreeMap<String, Card>,
}

#[cfg(test)]
pub(super) struct Gate {
    pub(super) barrier: std::sync::Arc<tokio::sync::Barrier>,
    pub(super) wait_queued: usize,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static AFTER_PROMPT_GATE: std::cell::RefCell<Option<Gate>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_PROMPT_GATE: std::cell::RefCell<Option<Gate>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_SNAPSHOT_GATE: std::cell::RefCell<Option<Gate>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
async fn hit_gate(
    slot: &'static std::thread::LocalKey<std::cell::RefCell<Option<Gate>>>,
    rx: &mpsc::UnboundedReceiver<acp::Event>,
) {
    let gate = slot.with(|cell| cell.borrow_mut().take());
    if let Some(gate) = gate {
        gate.barrier.wait().await;
        gate.barrier.wait().await;
        while rx.len() < gate.wait_queued && !rx.is_closed() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

fn error_kind(error: &AcpError) -> ErrorKind {
    match error {
        AcpError::NotSignedIn => ErrorKind::Auth,
        AcpError::Stopped(_)
        | AcpError::NotFound
        | AcpError::Spawn
        | AcpError::UnsupportedVersion(_) => ErrorKind::Other,
        AcpError::MalformedFrame => ErrorKind::InvalidResponse,
        AcpError::SlowStart => ErrorKind::Timeout,
        AcpError::Rpc { .. } => ErrorKind::Server,
    }
}

fn card_outcome(status: Option<&str>) -> Option<ToolOutcome> {
    let is_error = match status? {
        "completed" => false,
        "failed" => true,
        _ => return None,
    };
    Some(ToolOutcome::Completed {
        is_error,
        exit: None,
    })
}

fn unknown_log(
    kind: UnknownKind,
    request: bool,
    replay: bool,
    method: Option<&'static str>,
    raw: &Value,
) -> LogEvent {
    let mut record = acp::unknown_record(kind, request, replay, raw);
    record.method = method.map(str::to_owned);
    LogEvent::AcpUnknown(record)
}

impl Agent {
    pub(super) async fn close_acp(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let Some(mut acp) = self.acp.take() else {
            return;
        };
        acp.link.close().await;
        let _ = self.drain_acp(&mut acp.events, None, None, events).await;
    }

    pub(super) fn run_external(
        &mut self,
        pending: Pending,
        fresh: Vec<InputId>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Pin<Box<impl Future<Output = TurnOutcome>>> {
        Box::pin(self.run_external_unboxed(pending, fresh, commands, events))
    }

    async fn run_external_unboxed(
        &mut self,
        mut pending: Pending,
        ids: Vec<InputId>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> TurnOutcome {
        let live = match self.acp.take() {
            Some(mut acp) => match self.drain_acp(&mut acp.events, None, None, events).await {
                None => Some(acp),
                Some(_) => {
                    self.settle_acp(acp, false, events).await;
                    None
                }
            },
            None => None,
        };
        let mut acp = match live {
            Some(acp) => acp,
            None => match self.start_acp(commands, events).await {
                Ok(acp) => acp,
                Err(outcome) => return *outcome,
            },
        };

        let step = {
            let track = self.track();
            track.step += 1;
            track.step
        };
        self.track().step_accepted = false;
        let blocks = self.stage_input(&mut pending, step);
        emit(events, AgentEvent::StepStarted { step }).await;
        if !ids.is_empty() {
            self.log_delivered(&ids, step, events).await;
            emit(events, AgentEvent::InputDelivered { ids, step }).await;
        }

        let mut stream = LiveStream::default();
        let control = acp.link.control();
        #[cfg(test)]
        hit_gate(&BEFORE_PROMPT_GATE, &acp.events).await;
        let waited = self
            .wait_acp(
                acp.link.prompt(blocks),
                (&mut acp.events, Some(&control)),
                Some(&mut stream),
                commands,
                events,
            )
            .await;

        let (err, keep) = match waited {
            Wait::Done(Ok(response), ended) => {
                #[cfg(test)]
                hit_gate(&AFTER_PROMPT_GATE, &acp.events).await;
                let drained = self
                    .drain_acp(&mut acp.events, Some(&control), Some(&mut stream), events)
                    .await;
                if response.stop_reason != wire::StopReason::Cancelled {
                    self.close_block(&mut stream, events).await;
                }
                self.settle_cards(&mut stream, events).await;
                let alive = ended.is_none() && drained.is_none();
                self.settle_acp(acp, alive, events).await;
                return self
                    .finish_prompt(response.stop_reason, &mut pending, &stream.asm, events)
                    .await;
            }
            Wait::Cancelled => (None, false),
            Wait::Done(Err(err), ended) => {
                let drained = self
                    .drain_acp(&mut acp.events, Some(&control), Some(&mut stream), events)
                    .await;
                let keep =
                    ended.is_none() && drained.is_none() && matches!(err, AcpError::Rpc { .. });
                (Some(err), keep)
            }
        };
        self.settle_acp(acp, keep, events).await;
        self.settle_cards(&mut stream, events).await;
        self.restore(&mut pending);
        self.keep_partial(&stream.asm);
        self.end_external_step(events).await;
        self.stop_outcome(err)
    }

    async fn start_acp(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<Acp, Box<TurnOutcome>> {
        let Some(launch) = self.provider().external() else {
            return Err(Box::new(self.failed_acp(&AcpError::Spawn)));
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let started = self
            .wait_acp(
                Link::start(launch, acp::process_env, tx),
                (&mut rx, None),
                None,
                commands,
                events,
            )
            .await;
        let err = match started {
            Wait::Done(Ok(link), None) => {
                let mut acp = Acp { link, events: rx };
                let control = acp.link.control();
                let opened = self
                    .wait_acp(
                        acp.link.open(None),
                        (&mut acp.events, Some(&control)),
                        None,
                        commands,
                        events,
                    )
                    .await;
                let err = match opened {
                    Wait::Done(Ok(opened), ended) => {
                        let drained = self
                            .drain_acp(&mut acp.events, Some(&control), None, events)
                            .await;
                        match ended.or(drained) {
                            Some(err) => Some(err),
                            None => {
                                self.log_acp_session(opened.session_id, events).await;
                                return Ok(acp);
                            }
                        }
                    }
                    Wait::Done(Err(err), _) => Some(err),
                    Wait::Cancelled => None,
                };
                self.settle_acp(acp, false, events).await;
                return Err(Box::new(self.stop_outcome(err)));
            }
            Wait::Done(Ok(link), Some(err)) => {
                link.stop().await;
                Some(err)
            }
            Wait::Done(Err(err), _) => Some(err),
            Wait::Cancelled => None,
        };
        let _ = self.drain_acp(&mut rx, None, None, events).await;
        Err(Box::new(self.stop_outcome(err)))
    }

    async fn wait_acp<T>(
        &mut self,
        work: impl Future<Output = T>,
        (rx, control): (&mut mpsc::UnboundedReceiver<acp::Event>, Option<&Control>),
        mut stream: Option<&mut LiveStream>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Wait<T> {
        tokio::pin!(work);
        let processes = self.processes.clone();
        let mailbox = self.mailbox.clone();
        let mut rx_open = true;
        let mut ended = None;
        loop {
            tokio::select! {
                biased;
                command = commands.recv() => {
                    if self.on_command(command, events).await {
                        return Wait::Cancelled;
                    }
                }
                done = self.queue.done() => self.finish(done, events).await,
                () = processes.changed() => self.drain_processes(events).await,
                () = mailbox.arrived() => self.accept_mail(events).await,
                output = &mut work => return Wait::Done(output, ended),
                event = rx.recv(), if rx_open => match event {
                    Some(acp::Event::Ended(err)) => {
                        ended.get_or_insert(err);
                    }
                    Some(event) => {
                        self.handle_acp(event, control, stream.as_deref_mut(), events)
                            .await;
                    }
                    None => rx_open = false,
                },
            }
        }
    }

    async fn drain_acp(
        &mut self,
        rx: &mut mpsc::UnboundedReceiver<acp::Event>,
        control: Option<&Control>,
        mut stream: Option<&mut LiveStream>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Option<AcpError> {
        let count = rx.len();
        let mut queued = Vec::with_capacity(count);
        for _ in 0..count {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            queued.push(event);
        }
        #[cfg(test)]
        if stream.is_none() {
            hit_gate(&AFTER_SNAPSHOT_GATE, rx).await;
        }
        let disconnected = rx.is_closed() && rx.is_empty();
        let mut ended = None;
        for event in queued {
            match event {
                acp::Event::Ended(err) => {
                    ended.get_or_insert(err);
                }
                other => {
                    self.handle_acp(other, control, stream.as_deref_mut(), events)
                        .await;
                }
            }
        }
        if disconnected {
            Some(ended.unwrap_or(AcpError::Stopped(None)))
        } else {
            ended
        }
    }

    async fn handle_acp(
        &mut self,
        event: acp::Event,
        control: Option<&Control>,
        stream: Option<&mut LiveStream>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        match event {
            acp::Event::Update {
                update,
                replay,
                in_prompt,
            } => {
                self.map_update(update, replay, in_prompt, stream, events)
                    .await;
            }
            acp::Event::Unknown {
                kind,
                request,
                replay,
                known_method,
                raw,
            } => {
                let record = unknown_log(kind, request, replay, known_method, &raw);
                self.log(events, record).await;
            }
            acp::Event::Permission { id, .. } => {
                if let Some(control) = control {
                    let _ = control.queue_permission(&id, None);
                }
            }
            acp::Event::Ended(_) => {}
        }
    }

    async fn log_acp_session(&mut self, session_id: String, events: &mpsc::Sender<AgentEvent>) {
        self.publish_spend(events).await;
        let result = self.with_log_writer(|agent, mut writer| {
            loop {
                let (held, generation) = crate::session::held_with_generation();
                if held.has_secret_check_match(&session_id) {
                    break LogWrite::unlogged();
                }
                let record = LogEvent::AcpSession {
                    session_id: session_id.clone(),
                };
                if let Ok(result) = agent.record_logged_at(
                    writer.as_deref_mut(),
                    record,
                    Durability::Flush,
                    Some(generation),
                ) {
                    break result;
                }
            }
        });
        if let Some(reason) = result.failure {
            emit(events, AgentEvent::LogDisabled { reason }).await;
        }
    }

    fn stage_input(&mut self, pending: &mut Pending, step: u32) -> Vec<wire::PromptBlock> {
        self.withdraw(pending, MODEL_CANT_TAKE, step);
        pending
            .user
            .iter()
            .flatten()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => {
                    let text = text.clone();
                    Some(wire::PromptBlock::Text { text })
                }
                _ => None,
            })
            .collect()
    }

    async fn log_update(
        &mut self,
        update: &wire::SessionUpdate,
        replay: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let raw = serde_json::to_value(update).unwrap_or(Value::Null);
        let record = unknown_log(UnknownKind::UnknownUpdate, false, replay, None, &raw);
        self.log(events, record).await;
    }

    async fn map_update(
        &mut self,
        update: wire::SessionUpdate,
        replay: bool,
        in_prompt: bool,
        stream: Option<&mut LiveStream>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        use ChunkKind::{Text, Thinking};
        use wire::{ChunkContent, SessionUpdate, TextBlock};

        let live = stream.filter(|_| in_prompt);
        if replay {
            if live.is_none() {
                self.log_update(&update, replay, events).await;
            }
            return;
        }
        match (update, live) {
            (
                SessionUpdate::AgentMessageChunk {
                    content: ChunkContent::Text(TextBlock::Text { text }),
                },
                Some(stream),
            ) => self.push_chunk(stream, Text, text, events).await,
            (
                SessionUpdate::AgentThoughtChunk {
                    content: ChunkContent::Text(TextBlock::Text { text }),
                },
                Some(stream),
            ) => self.push_chunk(stream, Thinking, text, events).await,
            (ref update @ SessionUpdate::ToolCall(ref info), Some(stream))
            | (ref update @ SessionUpdate::ToolCallUpdate(ref info), Some(stream)) => {
                if !self.handle_card(info, stream, events).await {
                    self.log_update(update, replay, events).await;
                }
            }
            (SessionUpdate::Plan { entries }, _) => self.apply_plan(entries, events).await,
            (SessionUpdate::UsageUpdate { used, size, .. }, _) => {
                self.apply_usage(used, size, events).await;
            }
            (ref update @ SessionUpdate::SessionInfoUpdate { ref title, .. }, _) => {
                if !self.apply_session_info(title.as_deref(), events).await {
                    self.log_update(update, replay, events).await;
                }
            }
            (other, _) => self.log_update(&other, replay, events).await,
        }
    }

    fn checked_card(&self, info: &wire::ToolCallUpdate) -> ToolDisplay {
        let action = match info.kind.as_deref() {
            Some("read") => ToolAction::Read,
            Some("edit" | "delete" | "move") => ToolAction::Edit,
            Some("search") => ToolAction::Search,
            Some("fetch") => ToolAction::Fetch,
            _ => ToolAction::Run,
        };
        let mut display = ToolDisplay {
            action,
            verbs: None,
            target: String::new(),
            output: OutputKind::None,
            view: None,
            title: info.title.clone().filter(|t| !t.is_empty()),
            purpose: ToolPurpose::Run,
        };
        if !self.rejection_display_is_safe(&display) {
            display.title = None;
        }
        display
    }

    async fn handle_card(
        &mut self,
        info: &wire::ToolCallUpdate,
        stream: &mut LiveStream,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        match stream.cards.get(&info.tool_call_id) {
            Some(card) if card.finished => return false,
            Some(_) => {}
            None => {
                self.close_block(stream, events).await;
                let block = stream.next_index;
                stream.next_index += 1;
                let turn = self.track().index;
                let step = self.track().step;
                let call_id = format!("acp-{turn}-{}", stream.cards.len() + 1);
                let display = self.checked_card(info);
                let opened = Instant::now();
                self.emit(
                    events,
                    AgentEvent::ToolCallRequested {
                        step,
                        block,
                        call_id: call_id.clone(),
                        tool: ACP_STEP_TOOL.to_owned(),
                        input: Value::Null,
                        display,
                        refused: false,
                    },
                )
                .await;
                self.emit(
                    events,
                    AgentEvent::ToolCallStarted {
                        call_id: call_id.clone(),
                        cwd: String::new(),
                        movable: false,
                        file: None,
                    },
                )
                .await;
                stream.cards.insert(
                    info.tool_call_id.clone(),
                    Card {
                        call_id,
                        opened,
                        finished: false,
                    },
                );
            }
        }
        if let Some(outcome) = card_outcome(info.status.as_deref())
            && let Some(card) = stream.cards.get_mut(&info.tool_call_id)
        {
            card.finished = true;
            self.finish_card(card.call_id.clone(), outcome, card.opened, events)
                .await;
        }
        true
    }

    async fn finish_card(
        &mut self,
        call_id: String,
        outcome: ToolOutcome,
        opened: Instant,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        self.emit(
            events,
            AgentEvent::ToolCallFinished {
                call_id,
                outcome,
                output: output_view(&Captured::default()),
                facts: Vec::new(),
                state: None,
                duration_ms: millis(opened.elapsed()),
                result: None,
                process: None,
                attachments: Vec::new(),
                notes: Vec::new(),
                typed: None,
            },
        )
        .await;
    }

    async fn settle_cards(&mut self, stream: &mut LiveStream, events: &mpsc::Sender<AgentEvent>) {
        for card in stream.cards.values_mut() {
            if !card.finished {
                card.finished = true;
                let call_id = card.call_id.clone();
                self.finish_card(call_id, ToolOutcome::Cancelled, card.opened, events)
                    .await;
            }
        }
    }

    async fn apply_plan(
        &mut self,
        entries: Vec<wire::PlanEntry>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let items: Vec<TodoItem> = entries
            .into_iter()
            .map(|entry| TodoItem {
                text: entry.content,
                status: match entry.status.as_str() {
                    "in_progress" => TodoStatus::InProgress,
                    "completed" => TodoStatus::Completed,
                    _ => TodoStatus::Pending,
                },
                section: None,
            })
            .collect();
        self.todos_provenance = todo_provenance(&items, None);
        self.todos = items;
        self.emit_todos_updated(events, None).await;
    }

    async fn apply_usage(&mut self, used: u64, size: u64, events: &mpsc::Sender<AgentEvent>) {
        self.fill.external = Some((used, size));
        let changed = self.context_changed();
        emit(events, changed).await;
    }

    async fn apply_session_info(
        &mut self,
        title: Option<&str>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        let Some(name) = title
            .filter(|raw| self.display_text_is_safe(raw))
            .and_then(naming::cleaned)
            .filter(|name| self.display_text_is_safe(name))
        else {
            return false;
        };
        if self.naming.last_name.as_deref() != Some(name.as_str()) {
            self.name_session(name, events).await;
        }
        true
    }

    async fn push_chunk(
        &mut self,
        stream: &mut LiveStream,
        kind: ChunkKind,
        text: String,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let track = self.track();
        if track.first_byte_ms.is_none() {
            track.first_byte_ms = Some(track.elapsed_ms());
        }
        if let Some((_, open_kind)) = stream.open
            && open_kind != kind
        {
            self.close_block(stream, events).await;
        }
        let index = match stream.open {
            Some((index, _)) => index,
            None => {
                let index = stream.next_index;
                stream.next_index += 1;
                stream.open = Some((index, kind));
                let block = match kind {
                    ChunkKind::Text => ContentBlock::Text {
                        text: String::new(),
                    },
                    ChunkKind::Thinking => ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    },
                };
                let start = ProviderEvent::BlockStart { index, block };
                self.emit_provider(stream, start, events).await;
                index
            }
        };
        let delta = match kind {
            ChunkKind::Text => Delta::Text(text),
            ChunkKind::Thinking => Delta::Thinking(text),
        };
        let event = ProviderEvent::BlockDelta { index, delta };
        self.emit_provider(stream, event, events).await;
    }

    async fn close_block(&mut self, stream: &mut LiveStream, events: &mpsc::Sender<AgentEvent>) {
        if let Some((index, _)) = stream.open.take() {
            let stop = ProviderEvent::BlockStop { index };
            self.emit_provider(stream, stop, events).await;
        }
    }

    async fn emit_provider(
        &mut self,
        stream: &mut LiveStream,
        event: ProviderEvent,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if let Some(shown) = translate(&event, &self.toolbox, &stream.asm) {
            for out in mask_live(&mut stream.tails, shown) {
                self.emit(events, out).await;
            }
        }
        let _ = stream.asm.apply(event);
    }

    async fn settle_acp(&mut self, mut acp: Acp, keep: bool, events: &mpsc::Sender<AgentEvent>) {
        if keep {
            self.acp = Some(acp);
        } else {
            acp.link.stop().await;
            let _ = self.drain_acp(&mut acp.events, None, None, events).await;
        }
    }

    fn stop_outcome(&mut self, err: Option<AcpError>) -> TurnOutcome {
        match err {
            Some(err) => self.failed_acp(&err),
            None => self.cancelled(),
        }
    }

    fn failed_acp(&mut self, err: &AcpError) -> TurnOutcome {
        self.failed(error_kind(err), err.to_string())
    }

    async fn end_external_step(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let step = self.track().step;
        let model = self.session.model.clone();
        self.end_step(step, None, &model, &[], false, None, events)
            .await;
    }

    async fn finish_prompt(
        &mut self,
        stop_reason: wire::StopReason,
        pending: &mut Pending,
        asm: &Assembler,
        events: &mpsc::Sender<AgentEvent>,
    ) -> TurnOutcome {
        use wire::StopReason as AcpStop;

        let end = withdraw::pending_end(&self.history, pending);
        self.accept_at(end, events).await;
        let opened = self.commit_pending_input(pending, events).await;
        let mapped = match stop_reason {
            AcpStop::EndTurn => Some(StopReason::EndTurn),
            AcpStop::MaxTokens => Some(StopReason::MaxTokens),
            AcpStop::MaxTurnRequests => Some(StopReason::Other("max_turn_requests".to_owned())),
            AcpStop::Refusal => Some(StopReason::Refusal),
            AcpStop::Cancelled => None,
        };
        let Some(stop_reason) = mapped else {
            self.log_heard(opened, events).await;
            self.keep_partial(asm);
            self.end_external_step(events).await;
            return self.cancelled();
        };
        let model = self.session.model.clone();
        let content: Vec<ContentBlock> = asm
            .blocks()
            .filter(|block| matches!(block, ContentBlock::Text { text } if !text.is_empty()))
            .cloned()
            .collect();
        let committed = !content.is_empty();
        if committed {
            let reply = Message {
                role: Role::Assistant,
                content,
            };
            self.history.push(reply.clone());
            self.sync_history();
            self.commit_record(reply, Some(model.clone()), None, events)
                .await;
            self.track().committed_steps += 1;
        }
        self.log_heard(opened, events).await;
        self.end_external_step(events).await;
        TurnOutcome::Completed {
            stop_reason,
            model,
            usage: None,
            cost: None,
            committed,
            steps: 1,
            tool_calls: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use wisp_protocol::ExitStatus;

    use super::*;

    #[test]
    fn error_kind_maps_every_acp_error() {
        let exit = Some(ExitStatus::Code { code: 1 });
        for (error, want) in [
            (AcpError::NotSignedIn, ErrorKind::Auth),
            (AcpError::Stopped(exit), ErrorKind::Other),
            (AcpError::Stopped(None), ErrorKind::Other),
            (AcpError::NotFound, ErrorKind::Other),
            (AcpError::Spawn, ErrorKind::Other),
            (AcpError::UnsupportedVersion(2), ErrorKind::Other),
            (AcpError::MalformedFrame, ErrorKind::InvalidResponse),
            (AcpError::SlowStart, ErrorKind::Timeout),
            (AcpError::Rpc { code: -32005 }, ErrorKind::Server),
        ] {
            assert_eq!(error_kind(&error), want, "{error:?}");
        }
    }
}
