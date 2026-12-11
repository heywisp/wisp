use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
#[cfg(unix)]
use tokio_util::sync::CancellationToken;
use wisp_protocol::log::{LogEvent, StepBlocks, UnknownKind};
#[cfg(unix)]
use wisp_protocol::plugin::PluginNote;
#[cfg(unix)]
use wisp_protocol::settings::PROVIDER_ANTIGRAVITY;
use wisp_protocol::{
    AgentEvent, ClientCommand, CompactionEngine, CompactionFailure, ContentBlock, DiffView, Effort,
    ErrorKind, ExitStatus, Fact, ImageSource, InputId, Message, NOTHING_TO_COMPACT, OutputKind,
    Role, Scope, SourceInfo, StopReason, TodoItem, TodoStatus, ToolAction, ToolDisplay,
    ToolOutcome, ToolPurpose, ToolView, TurnOutcome, Usage,
};
use wisp_tool_text::code::{check_side, line_count};
use wisp_tool_text::output::{command_display, first_line};

use super::compact::{Outcome, cancelled, no_summary};
use super::{
    Agent, Durability, LiveTail, LogWrite, Pending, emit, mask_live, millis, naming, output_view,
    todo_provenance, translate, withdraw,
};
#[cfg(unix)]
use crate::acp::bridge::{self, Bridge, BridgeCall};
use crate::acp::{self, AcpError, Control, Link, OpenSource, wire};
use crate::call::OutputSink;
#[cfg(unix)]
use crate::jobs::exec::pty::own_binary;
use crate::models::list::{ListMeta, ModelList};
use crate::plugin::convert;
use crate::provider::anthropic::forms::{call_names, flat_line, result_line};
use crate::provider::{
    Assembler, Delta, IMAGE_PLACEHOLDER, MODEL_CANT_TAKE, ProviderEvent, anthropic, foreign,
};
use crate::workspace::Workspace;

pub(super) const ACP_STEP_TOOL: &str = "acp_step";
const COMPACT_NAME: &str = "compact";

struct ModelOffer {
    id: String,
    current: Option<String>,
    values: Vec<String>,
}

impl ModelOffer {
    fn needed(&self, wanted: &str) -> Option<String> {
        (self.current.as_deref() != Some(wanted) && self.values.iter().any(|v| v == wanted))
            .then(|| self.id.clone())
    }
}

#[derive(Default)]
struct Offers {
    model: Option<ModelOffer>,
    level: Option<ModelOffer>,
}

impl Offers {
    fn set_current(&mut self, id: &str, value: String) {
        if let Some(current) = [self.model.as_mut(), self.level.as_mut()]
            .into_iter()
            .flatten()
            .find(|o| o.id == id)
        {
            current.current = Some(value);
        }
    }

    fn levels(&self) -> Vec<Effort> {
        self.level
            .as_ref()
            .into_iter()
            .flat_map(|offer| offer.values.iter())
            .filter_map(|v| v.parse().ok())
            .collect()
    }

    fn listed(&self, previous: Option<&ModelList>) -> Option<(ModelList, ListMeta)> {
        let model = self.model.as_ref()?;
        let mut list = ModelList::from_offer(model.values.iter().cloned(), &self.levels()).ok()?;
        if let Some(previous) = previous {
            list = list.keep_levels(previous, model.current.as_deref());
        }
        let default_model = model
            .current
            .as_deref()
            .filter(|id| list.find(id).is_some())
            .map(str::to_owned)
            .or_else(|| list.ids().into_iter().next());
        let meta = ListMeta {
            default_model,
            ..ListMeta::default()
        };
        Some((list, meta))
    }
}

pub(super) struct Acp {
    link: Link,
    events: mpsc::UnboundedReceiver<acp::Event>,
    offer: Offers,
    cancel_limit: Duration,
    tools: WispTools,
}

#[derive(Default)]
struct WispTools {
    #[cfg(unix)]
    bridge: Option<Bridge>,
    #[cfg(unix)]
    watch: Option<Duration>,
    #[cfg(unix)]
    since: Option<tokio::time::Instant>,
}

enum Served {
    #[cfg(unix)]
    Call(BridgeCall),
    #[cfg(unix)]
    Reached(bool),
    Closed,
}

impl WispTools {
    fn end_prompt(&mut self) {
        #[cfg(unix)]
        if let Some(bridge) = &mut self.bridge {
            bridge.end_prompt();
        }
    }

    async fn close(&mut self) {
        #[cfg(unix)]
        if let Some(bridge) = self.bridge.take() {
            bridge.close().await;
        }
    }

    async fn next(&mut self) -> Served {
        #[cfg(unix)]
        if let Some(bridge) = &mut self.bridge {
            let watched = self.watch.map(|limit| {
                let since = *self.since.get_or_insert_with(tokio::time::Instant::now);
                bridge.reached(limit.saturating_sub(since.elapsed()))
            });
            return tokio::select! {
                biased;
                Some(reached) = async { Some(watched?.await) } => {
                    self.watch = None;
                    Served::Reached(reached)
                }
                call = bridge.next_call() => call.map_or(Served::Closed, Served::Call),
            };
        }
        Served::Closed
    }
}

async fn next_served(tools: &mut Option<&mut WispTools>) -> Served {
    match tools {
        Some(tools) => tools.next().await,
        None => Served::Closed,
    }
}

enum Wait<T> {
    Done(T, Option<AcpError>),
    Cancelled,
    TimedOut,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    Text,
    Thinking,
}

struct Card {
    call_id: Option<String>,
    opened: Instant,
    finished: bool,
    frame: wire::ToolCallUpdate,
    facts: Vec<Fact>,
}

#[derive(Default)]
struct LiveStream {
    asm: Assembler,
    tails: BTreeMap<usize, LiveTail>,
    open: Option<(usize, ChunkKind)>,
    next_index: usize,
    cards: BTreeMap<String, Card>,
    opened: usize,
    cancelling: bool,
}

struct AcpIo<'a> {
    rx: &'a mut mpsc::UnboundedReceiver<acp::Event>,
    control: Option<&'a Control>,
    offer: Option<&'a mut Offers>,
    stream: Option<&'a mut LiveStream>,
    tools: Option<&'a mut WispTools>,
}

impl<'a> AcpIo<'a> {
    fn bare(rx: &'a mut mpsc::UnboundedReceiver<acp::Event>) -> Self {
        Self {
            rx,
            control: None,
            offer: None,
            stream: None,
            tools: None,
        }
    }

    fn of(
        rx: &'a mut mpsc::UnboundedReceiver<acp::Event>,
        control: &'a Control,
        offer: &'a mut Offers,
    ) -> Self {
        Self {
            control: Some(control),
            offer: Some(offer),
            ..Self::bare(rx)
        }
    }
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
        AcpError::AuthRequired
        | AcpError::Stopped(_)
        | AcpError::NotFound
        | AcpError::Spawn
        | AcpError::UnsupportedVersion(_) => ErrorKind::Other,
        AcpError::MalformedFrame => ErrorKind::InvalidResponse,
        AcpError::SlowStart => ErrorKind::Timeout,
        AcpError::Rpc { .. } | AcpError::ModelRefused { .. } => ErrorKind::Server,
    }
}

fn pick_allow(options: &[wire::PermissionOption]) -> Option<&wire::PermissionOption> {
    options
        .iter()
        .find(|opt| opt.kind == "allow_once")
        .or_else(|| options.iter().find(|opt| opt.kind == "allow_always"))
}

fn pick_reject(options: &[wire::PermissionOption]) -> Option<&wire::PermissionOption> {
    options
        .iter()
        .find(|opt| opt.kind == "reject_once")
        .or_else(|| options.iter().find(|opt| opt.kind == "reject_always"))
}

fn path_in_dirs(raw: &str, root: Option<&Path>, dirs: &[PathBuf]) -> bool {
    let path = Path::new(raw);
    let joined = match (path.is_relative(), root) {
        (true, Some(root)) => root.join(path),
        _ => path.to_path_buf(),
    };
    if joined.components().any(|c| c == Component::ParentDir) {
        return true;
    }
    let canon = std::fs::canonicalize(&joined).ok();
    let paths = [Some(joined.as_path()), canon.as_deref()];
    dirs.iter().any(|dir| {
        let dir_canon = std::fs::canonicalize(dir).ok();
        let folders = [Some(dir.as_path()), dir_canon.as_deref()];
        for p in paths.into_iter().flatten() {
            for f in folders.into_iter().flatten() {
                if p.starts_with(f) || f.starts_with(p) {
                    return true;
                }
            }
        }
        false
    })
}

fn location_paths(locations: Option<&[Value]>) -> impl Iterator<Item = &str> {
    locations
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("path").and_then(Value::as_str))
}

fn touches_wisp_dir(locations: Option<&[Value]>, root: Option<&Path>, dirs: &[PathBuf]) -> bool {
    if dirs.is_empty() {
        return false;
    }
    location_paths(locations).any(|path| path_in_dirs(path, root, dirs))
}

fn card_outcome(info: &wire::ToolCallUpdate) -> Option<ToolOutcome> {
    let is_error = match info.status.as_deref()? {
        "completed" => false,
        "failed" => true,
        _ => return None,
    };
    let exit = step_exit(info).map(|code| ExitStatus::Code { code });
    Some(ToolOutcome::Completed { is_error, exit })
}

fn step_action(info: &wire::ToolCallUpdate) -> ToolAction {
    match info.kind.as_deref() {
        Some("read") => ToolAction::Read,
        Some("edit" | "delete" | "move") => ToolAction::Edit,
        Some("search") => ToolAction::Search,
        Some("fetch") => ToolAction::Fetch,
        _ => ToolAction::Run,
    }
}

fn file_step(action: &ToolAction) -> bool {
    matches!(action, ToolAction::Read | ToolAction::Edit)
}

fn step_command(info: &wire::ToolCallUpdate) -> Option<&str> {
    if info.kind.as_deref() != Some("execute") {
        return None;
    }
    info.raw_input.as_ref()?.get("CommandLine")?.as_str()
}

fn step_exit(info: &wire::ToolCallUpdate) -> Option<i32> {
    step_command(info)?;
    let code = info.raw_output.as_ref()?.get("exit_code")?.as_i64()?;
    i32::try_from(code).ok()
}

fn step_diffs(info: &wire::ToolCallUpdate) -> impl Iterator<Item = (&str, Option<&str>, &str)> {
    info.content.iter().flatten().filter_map(|c| match c {
        wire::StepContent::Known(wire::StepItem::Diff {
            path,
            old_text,
            new_text,
        }) => Some((path.as_str(), old_text.as_deref(), new_text.as_str())),
        _ => None,
    })
}

fn step_path(info: &wire::ToolCallUpdate) -> Option<&str> {
    let title = info.title.as_deref().map(str::trim);
    let named = title.filter(|t| t.contains('/') && !t.contains(char::is_whitespace));
    step_diffs(info)
        .map(|(path, _, _)| path)
        .chain(location_paths(info.locations.as_deref()))
        .chain(named)
        .next()
}

fn step_text(info: &wire::ToolCallUpdate) -> String {
    let texts: Vec<&str> = info
        .content
        .iter()
        .flatten()
        .filter_map(|c| match c {
            wire::StepContent::Known(wire::StepItem::Content {
                content: wire::TextBlock::Text { text },
            }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    texts.join("\n")
}

fn strip_command_wrapper(text: &str, code: i32) -> &str {
    let head = format!("Command exited with code {code}.\n\nCommand output:");
    match text.strip_prefix(&head) {
        Some("") => "",
        Some(rest) => rest.strip_prefix('\n').unwrap_or(text),
        None => text,
    }
}

fn shown_path(raw: &str, workspace: &Workspace) -> String {
    let path = wisp_instructions::lexical(&workspace.root.join(raw));
    match path.strip_prefix(&workspace.root) {
        Ok(rest) if rest.as_os_str().is_empty() => ".".to_owned(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => workspace.shorten(&path),
    }
}

fn diff_view(path: Option<String>, old: &str, new: &str) -> Option<DiffView> {
    let fits = |text: &str| check_side(line_count(text), text.len(), "").is_ok();
    if !fits(old) || !fits(new) {
        return None;
    }
    let diff = wisp_diff::diff_texts(old, new);
    diff.has_changes().then(|| DiffView {
        path,
        old_path: None,
        language: None,
        hunks: diff.text(),
        added: diff.added,
        removed: diff.removed,
    })
}

fn waits(info: &wire::ToolCallUpdate) -> bool {
    step_action(info) == ToolAction::Edit
        && step_diffs(info).next().is_none()
        && card_outcome(info).is_none()
}

fn patch(card: &mut wire::ToolCallUpdate, frame: &wire::ToolCallUpdate) {
    let frame = frame.clone();
    card.title = frame.title.or(card.title.take());
    card.kind = frame.kind.or(card.kind.take());
    card.status = frame.status.or(card.status.take());
    card.content = frame.content.or(card.content.take());
    card.locations = frame.locations.or(card.locations.take());
    card.raw_input = frame.raw_input.or(card.raw_input.take());
    card.raw_output = frame.raw_output.or(card.raw_output.take());
}

fn reported_usage(raw: Option<&Value>, billing: wisp_protocol::Billing) -> Option<Usage> {
    let count = |key: &str| raw?.get(key)?.as_u64();
    Some(Usage {
        input_tokens: count("inputTokens")?,
        output_tokens: count("outputTokens")?,
        cache_read_input_tokens: count("cachedReadTokens").unwrap_or(0),
        cache_creation_input_tokens: count("cachedWriteTokens").unwrap_or(0),
        reasoning_tokens: count("thoughtTokens").unwrap_or(0),
        billing,
        ..Usage::default()
    })
}

fn turn_stop(stop_reason: wire::StopReason) -> Option<StopReason> {
    use wire::StopReason as AcpStop;

    match stop_reason {
        AcpStop::EndTurn => Some(StopReason::EndTurn),
        AcpStop::MaxTokens => Some(StopReason::MaxTokens),
        AcpStop::MaxTurnRequests => Some(StopReason::Other("max_turn_requests".to_owned())),
        AcpStop::Refusal => Some(StopReason::Refusal),
        AcpStop::Cancelled => None,
    }
}

#[cfg(unix)]
async fn antigravity_note(events: &mpsc::Sender<AgentEvent>, message: String) {
    let notes = vec![PluginNote {
        plugin: PROVIDER_ANTIGRAVITY.to_owned(),
        message,
    }];
    let event = AgentEvent::PluginsChanged {
        added: Vec::new(),
        updated: Vec::new(),
        removed: Vec::new(),
        kept: Vec::new(),
        notes,
        links: None,
    };
    emit(events, event).await;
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

pub(super) const CARRIED_OPEN: &str = "<earlier_turns>\nThe user didn't write this; Wisp added it \
    because this session doesn't have the chat's earlier turns. Thinking and the steps you took \
    with your own tools are left out; calls to Wisp's tools and their results are shown in square \
    brackets.";
pub(super) const CARRIED_CLOSE: &str = "</earlier_turns>";

pub(super) fn held_blocks(history: &[Message]) -> usize {
    history.iter().map(|m| m.content.len()).sum()
}

pub(super) fn held_before(history: &[Message], messages: usize, blocks: usize) -> usize {
    let earlier = messages.saturating_sub(1);
    held_blocks(history.get(..earlier).unwrap_or_default()) + blocks
}

fn carried_line(block: &ContentBlock, names: &BTreeMap<&str, &str>) -> Option<String> {
    match block {
        ContentBlock::Image { .. } => Some(IMAGE_PLACEHOLDER.to_owned()),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Some(result_line(names, tool_use_id, content, *is_error)),
        ContentBlock::Opaque { provider, .. } if provider != anthropic::PROVIDER => {
            foreign::text(block, anthropic::PROVIDER)
        }
        _ => flat_line(block, names),
    }
}

fn carried_text(
    history: &[Message],
    held: usize,
    lead: &BTreeSet<(usize, usize)>,
) -> Option<String> {
    let names = call_names(history);
    let mut skip = held;
    let mut turns = Vec::new();
    for (index, message) in history.iter().enumerate() {
        let start = skip.min(message.content.len());
        skip -= start;
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => continue,
        };
        let lines: Vec<String> = message
            .content
            .iter()
            .enumerate()
            .skip(start)
            .filter(|(block, _)| !lead.contains(&(index, *block)))
            .filter_map(|(_, block)| carried_line(block, &names))
            .collect();
        if !lines.is_empty() {
            turns.push(format!("<{role}>\n{}\n</{role}>", lines.join("\n")));
        }
    }
    if turns.is_empty() {
        return None;
    }
    let text = format!("{CARRIED_OPEN}\n{}\n{CARRIED_CLOSE}", turns.join("\n"));
    Some(crate::session::read_held().mask(&text))
}

pub(super) fn unloaded_by_agy(own: &str, root: Option<&SourceInfo>) -> Option<String> {
    match root {
        Some(root) if root.scope == Scope::Project => {
            wisp_instructions::without_project_file(own, &root.sha256)
        }
        _ => Some(own.to_owned()),
    }
}

impl Agent {
    pub(super) fn close_acp(
        &mut self,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Pin<Box<impl Future<Output = ()>>> {
        Box::pin(self.close_acp_unboxed(events))
    }

    async fn close_acp_unboxed(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let Some(mut acp) = self.acp.take() else {
            return;
        };
        acp.link.close().await;
        acp.tools.close().await;
        let _ = self.drain_acp(AcpIo::bare(&mut acp.events), events).await;
    }

    pub(super) async fn drop_acp_session(&mut self, events: &mpsc::Sender<AgentEvent>) {
        self.acp_session_id = None;
        self.acp_held = 0;
        self.acp_needs_instructions = true;
        self.fill.external = None;
        self.close_acp(events).await;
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
        mut ids: Vec<InputId>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> TurnOutcome {
        self.agents.latch_secretless_below();
        loop {
            let outcome = self
                .external_prompt(&mut pending, ids, commands, events)
                .await;
            if !matches!(outcome, TurnOutcome::Completed { .. }) {
                return outcome;
            }
            if let Some(super::child::ReportEnd::Invalid(message)) = self.report_end() {
                return self.failed(ErrorKind::Other, message);
            }
            if self.track().stopped || self.agents.restarting() {
                return outcome;
            }
            match self.nudge(&mut pending, commands, events).await {
                ControlFlow::Continue(nudged) => ids = nudged,
                ControlFlow::Break(()) => return outcome,
            }
        }
    }

    async fn external_prompt(
        &mut self,
        pending: &mut Pending,
        ids: Vec<InputId>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> TurnOutcome {
        let mut acp = match self.open_acp(commands, events).await {
            Ok(acp) => acp,
            Err(err) => return self.stop_outcome(err),
        };
        if let Err((err, keep)) = self.apply_model(&mut acp, commands, events).await {
            self.settle_acp(acp, keep, events).await;
            return self.stop_outcome(err);
        }

        let step = {
            let track = self.track();
            track.step += 1;
            track.step
        };
        self.track().step_accepted = false;
        let blocks = self.stage_input(pending, step, acp.link.supports_images());
        emit(events, AgentEvent::StepStarted { step }).await;
        if !ids.is_empty() {
            self.log_delivered(&ids, step, events).await;
            emit(events, AgentEvent::InputDelivered { ids, step }).await;
        }

        let mut stream = LiveStream::default();
        match self
            .prompt_acp(acp, blocks, Some(&mut stream), commands, events)
            .await
        {
            Ok((stop_reason, usage)) => {
                self.acp_needs_instructions = false;
                self.finish_prompt(stop_reason, usage, pending, &stream.asm, events)
                    .await
            }
            Err(err) => {
                if self.acp.is_some() {
                    self.acp_needs_instructions = false;
                }
                self.restore(pending);
                self.keep_partial(&stream.asm);
                self.end_external_step(None, events).await;
                self.stop_outcome(err)
            }
        }
    }

    async fn open_acp(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<Acp, Option<AcpError>> {
        if let Some(mut acp) = self.acp.take() {
            let control = acp.link.control();
            let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
            if self.drain_acp(io, events).await.is_none() {
                return Ok(acp);
            }
            self.settle_acp(acp, false, events).await;
        }
        self.start_acp(commands, events).await
    }

    async fn prompt_acp(
        &mut self,
        mut acp: Acp,
        blocks: Vec<wire::PromptBlock>,
        mut stream: Option<&mut LiveStream>,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<(wire::StopReason, Option<Usage>), Option<AcpError>> {
        let control = acp.link.control();
        let cancel_limit = acp.cancel_limit;
        acp.tools.end_prompt();
        #[cfg(test)]
        hit_gate(&BEFORE_PROMPT_GATE, &acp.events).await;
        let (waited, esc_cancelled) = {
            let prompt = acp.link.prompt(blocks);
            tokio::pin!(prompt);
            let mut begun = false;
            let first = {
                let mut io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                io.stream = stream.as_deref_mut();
                io.tools = Some(&mut acp.tools);
                let work = std::future::poll_fn(|cx| {
                    begun = true;
                    prompt.as_mut().poll(cx)
                });
                self.wait_acp(work, io, None, commands, events).await
            };
            match first {
                Wait::Cancelled if !self.closed && begun => {
                    let deadline = tokio::time::Instant::now() + cancel_limit;
                    if let Some(stream) = stream.as_deref_mut() {
                        stream.cancelling = true;
                    }
                    let cancel_work = async {
                        let (_, reply) = tokio::join!(control.cancel(), prompt.as_mut());
                        reply
                    };
                    let mut io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                    io.stream = stream.as_deref_mut();
                    let second = self
                        .wait_acp(cancel_work, io, Some(deadline), commands, events)
                        .await;
                    (second, true)
                }
                other => (other, false),
            }
        };
        acp.tools.end_prompt();

        let (err, keep) = match waited {
            Wait::Done(Ok(response), ended) => {
                #[cfg(test)]
                hit_gate(&AFTER_PROMPT_GATE, &acp.events).await;
                let mut io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                io.stream = stream.as_deref_mut();
                let drained = self.drain_acp(io, events).await;
                let stop_reason = if esc_cancelled {
                    wire::StopReason::Cancelled
                } else {
                    response.stop_reason
                };
                if let Some(stream) = stream.as_deref_mut() {
                    if stop_reason != wire::StopReason::Cancelled {
                        self.close_block(stream, events).await;
                    }
                    self.settle_cards(stream, events).await;
                }
                let alive = ended.is_none() && drained.is_none();
                self.settle_acp(acp, alive, events).await;
                let usage = reported_usage(response.usage.as_ref(), self.account_billing());
                return Ok((stop_reason, usage));
            }
            Wait::Cancelled | Wait::TimedOut => (None, false),
            Wait::Done(Err(_), _) if esc_cancelled => (None, false),
            Wait::Done(Err(err), ended) => {
                let mut io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                io.stream = stream.as_deref_mut();
                let drained = self.drain_acp(io, events).await;
                let keep =
                    ended.is_none() && drained.is_none() && matches!(err, AcpError::Rpc { .. });
                (Some(err), keep)
            }
        };
        self.settle_acp(acp, keep, events).await;
        if let Some(stream) = stream {
            self.settle_cards(stream, events).await;
        }
        Err(err)
    }

    pub(super) async fn compact_on_agy(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Outcome {
        let engine = CompactionEngine::Native;
        let failed = |kind, message| Outcome::Failed {
            engine,
            kind,
            message,
            falls_back: false,
            too_large: None,
        };
        let ended = match self.open_acp(commands, events).await {
            Ok(acp) if self.acp_held == 0 => {
                self.settle_acp(acp, true, events).await;
                let held = CompactionFailure::Other(NOTHING_TO_COMPACT.to_owned());
                return failed(held, NOTHING_TO_COMPACT.to_owned());
            }
            Ok(acp) => {
                let text = format!("/{COMPACT_NAME}");
                let blocks = vec![wire::PromptBlock::Text { text }];
                self.prompt_acp(acp, blocks, None, commands, events).await
            }
            Err(err) => Err(err),
        };
        match ended {
            Ok((stop, usage)) => {
                let model = self.session.model.clone();
                self.charge(usage, &model, &[], false);
                match turn_stop(stop) {
                    Some(StopReason::EndTurn) => {
                        self.acp_needs_instructions = true;
                        Outcome::External
                    }
                    Some(other) => no_summary(engine, other, false),
                    None => cancelled(engine),
                }
            }
            Err(None) => cancelled(engine),
            Err(Some(err)) => failed(CompactionFailure::Error(error_kind(&err)), err.to_string()),
        }
    }

    async fn start_acp(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<Acp, Option<AcpError>> {
        let Some(mut launch) = self.provider().external() else {
            return Err(Some(AcpError::Spawn));
        };
        if let Some(tools) = &self.tools {
            launch.cwd = tools.workspace.root.clone();
        }
        let cancel_limit = launch.cancel_limit;
        let tools = self.serve_tools(&mut launch, events).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let started = self
            .wait_acp(
                Link::start(launch, acp::process_env, tx),
                AcpIo::bare(&mut rx),
                None,
                commands,
                events,
            )
            .await;
        let err = match started {
            Wait::Done(Ok(link), None) => {
                let mut acp = Acp {
                    link,
                    events: rx,
                    offer: Offers::default(),
                    cancel_limit,
                    tools,
                };
                let control = acp.link.control();
                let (logged_id, stale_id) = match self.acp_session_id.as_deref() {
                    Some(id) if self.display_text_is_safe(id) => (Some(id.to_owned()), false),
                    Some(_) => (None, true),
                    None => (None, false),
                };
                let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                let work = acp.link.open(logged_id.as_deref());
                let opened = self.wait_acp(work, io, None, commands, events).await;
                let err = match opened {
                    Wait::Done(Ok(opened), ended) => {
                        let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                        let drained = self.drain_acp(io, events).await;
                        match ended.or(drained) {
                            Some(err) => Some(err),
                            None => {
                                let changed = stale_id
                                    || self.acp_session_id.as_deref()
                                        != Some(opened.session_id.as_str());
                                let refused = changed
                                    && !self.log_acp_session(opened.session_id, events).await;
                                if refused && logged_id.is_some() {
                                    Some(AcpError::MalformedFrame)
                                } else {
                                    if refused {
                                        self.acp_session_id = None;
                                    }
                                    if !matches!(
                                        opened.source,
                                        OpenSource::Resumed | OpenSource::Loaded
                                    ) {
                                        self.acp_held = 0;
                                        self.acp_needs_instructions = true;
                                    }
                                    return Ok(acp);
                                }
                            }
                        }
                    }
                    Wait::Done(Err(err), _) => Some(err),
                    Wait::Cancelled | Wait::TimedOut => None,
                };
                self.settle_acp(acp, false, events).await;
                return Err(err);
            }
            Wait::Done(Ok(link), Some(err)) => {
                link.stop().await;
                Some(err)
            }
            Wait::Done(Err(err), _) => Some(err),
            Wait::Cancelled | Wait::TimedOut => None,
        };
        let _ = self.drain_acp(AcpIo::bare(&mut rx), events).await;
        Err(err)
    }

    async fn apply_model(
        &mut self,
        acp: &mut Acp,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<(), (Option<AcpError>, bool)> {
        let model = acp
            .offer
            .model
            .as_ref()
            .filter(|offer| !offer.values.contains(&self.session.model))
            .and_then(|offer| offer.current.clone())
            .unwrap_or_else(|| self.session.model.clone());
        if let Some(id) = acp.offer.model.as_ref().and_then(|o| o.needed(&model)) {
            self.set_acp_option(acp, (id.as_str(), model.as_str()), true, commands, events)
                .await?;
        }
        let levels = acp.offer.levels();
        let effort = wisp_protocol::settings::effort_on(&levels, Some(self.session.effort))
            .unwrap_or(self.session.effort);
        if model != self.session.model || effort != self.session.effort {
            self.apply_external_pair(model, effort, events).await;
        }
        let effort = self.session.effort.as_str();
        if let Some(id) = acp.offer.level.as_ref().and_then(|o| o.needed(effort)) {
            self.set_acp_option(acp, (id.as_str(), effort), false, commands, events)
                .await?;
        }
        Ok(())
    }

    async fn set_acp_option(
        &mut self,
        acp: &mut Acp,
        (id, value): (&str, &str),
        model_refusal: bool,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<(), (Option<AcpError>, bool)> {
        let control = acp.link.control();
        let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
        let work = acp.link.set_option(id, value);
        let waited = self.wait_acp(work, io, None, commands, events).await;
        match waited {
            Wait::Done(Ok(_), ended) => {
                let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                let drained = self.drain_acp(io, events).await;
                match ended.or(drained) {
                    Some(err) => Err((Some(err), false)),
                    None => Ok(()),
                }
            }
            Wait::Done(Err(AcpError::Rpc { code }), ended) => {
                let io = AcpIo::of(&mut acp.events, &control, &mut acp.offer);
                let drained = self.drain_acp(io, events).await;
                let keep = ended.is_none() && drained.is_none();
                let err = if model_refusal {
                    AcpError::ModelRefused { code }
                } else {
                    AcpError::Rpc { code }
                };
                Err((Some(err), keep))
            }
            Wait::Done(Err(err), _) => Err((Some(err), false)),
            Wait::Cancelled | Wait::TimedOut => Err((None, false)),
        }
    }

    async fn wait_acp<T>(
        &mut self,
        work: impl Future<Output = T>,
        mut io: AcpIo<'_>,
        deadline: Option<tokio::time::Instant>,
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
                () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                    return Wait::TimedOut;
                }
                output = &mut work => return Wait::Done(output, ended),
                event = io.rx.recv(), if rx_open => match event {
                    Some(acp::Event::Ended(err)) => {
                        ended.get_or_insert(err);
                    }
                    Some(event) => {
                        self.handle_acp(
                            event,
                            io.control,
                            io.offer.as_deref_mut(),
                            io.stream.as_deref_mut().map(|s| (s, true)),
                            events,
                        )
                        .await;
                    }
                    None => rx_open = false,
                },
                served = next_served(&mut io.tools), if io.tools.is_some() => match served {
                    #[cfg(unix)]
                    Served::Call(call) => {
                        let prompt = io.control.map(Control::prompt_stop).unwrap_or_default();
                        if let Some(stream) = io.stream.as_deref_mut() {
                            self.run_bridge_call(call, stream, prompt, commands, events)
                                .await;
                        }
                        if self.track().stopped {
                            return Wait::Cancelled;
                        }
                    }
                    #[cfg(unix)]
                    Served::Reached(reached) => {
                        if !reached {
                            antigravity_note(events, acp::NOT_REACHED.to_owned()).await;
                        }
                    }
                    Served::Closed => io.tools = None,
                },
            }
        }
    }

    async fn drain_acp(
        &mut self,
        mut io: AcpIo<'_>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Option<AcpError> {
        let count = io.rx.len();
        let mut queued = Vec::with_capacity(count);
        for _ in 0..count {
            let Ok(event) = io.rx.try_recv() else {
                break;
            };
            queued.push(event);
        }
        #[cfg(test)]
        if io.stream.is_none() {
            hit_gate(&AFTER_SNAPSHOT_GATE, io.rx).await;
        }
        let disconnected = io.rx.is_closed() && io.rx.is_empty();
        let mut ended = None;
        for event in queued {
            match event {
                acp::Event::Ended(err) => {
                    ended.get_or_insert(err);
                }
                other => {
                    self.handle_acp(
                        other,
                        io.control,
                        io.offer.as_deref_mut(),
                        io.stream.as_deref_mut().map(|s| (s, false)),
                        events,
                    )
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
        mut offer: Option<&mut Offers>,
        stream: Option<(&mut LiveStream, bool)>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let watched = matches!(
            &event,
            acp::Event::ConfigOptions { .. }
                | acp::Event::Update {
                    update: wire::SessionUpdate::ConfigOptionUpdate { .. },
                    ..
                }
        );
        let before = offer
            .as_deref()
            .filter(|_| watched)
            .and_then(|o| o.listed(self.provider().model_list().as_deref()));
        match event {
            acp::Event::Update {
                update,
                replay,
                in_prompt,
            } => {
                self.map_update(
                    update,
                    (replay, in_prompt),
                    offer.as_deref_mut(),
                    stream.map(|(s, _)| s),
                    events,
                )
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
            acp::Event::Permission { id, request } => {
                let live = stream
                    .filter(|(s, active)| *active && !s.cancelling)
                    .map(|(s, _)| s);
                self.handle_permission(&id, *request, control, live, events)
                    .await;
            }
            acp::Event::ConfigOptions { options, applied } => match (options.is_empty(), applied) {
                (false, _) => self.update_offer(offer.as_deref_mut(), &options),
                (true, None) => {
                    if let Some(offer) = offer.as_deref_mut() {
                        *offer = Offers::default();
                    }
                }
                (true, Some((id, value))) => {
                    if let Some(offer) = offer.as_deref_mut() {
                        offer.set_current(&id, value);
                    }
                }
            },
            acp::Event::Ended(_) => {}
        }
        let after = offer
            .as_deref()
            .filter(|_| watched)
            .and_then(|o| o.listed(self.provider().model_list().as_deref()));
        if after != before
            && let Some((list, meta)) = after
            && let Some(catalog) = self.endpoint_catalog.clone()
        {
            let alias = self.endpoint_name().to_owned();
            let now = self.clock.now().as_second();
            catalog.save_list(&alias, list, meta, now).await;
        }
    }

    fn update_offer(&self, offer: Option<&mut Offers>, options: &[wire::ConfigOption]) {
        if let Some(offer) = offer {
            *offer = self.model_offer(options);
        }
    }

    fn option_offer(
        &self,
        options: &[wire::ConfigOption],
        category: &str,
        keep: impl Fn(&str) -> bool,
    ) -> Option<ModelOffer> {
        let option = options
            .iter()
            .find(|opt| opt.category.as_deref() == Some(category))?;
        let accept = |t: &str| !t.is_empty() && self.display_text_is_safe(t) && keep(t);
        let values = option
            .options
            .iter()
            .flat_map(|choice| match choice {
                wire::ConfigChoice::Value(item) => std::slice::from_ref(item),
                wire::ConfigChoice::Group { options, .. } => options.as_slice(),
            })
            .filter(|item| accept(&item.value))
            .map(|item| item.value.clone())
            .collect();
        let current = &option.current_value;
        let current = accept(current).then(|| current.clone());
        Some(ModelOffer {
            id: option.id.clone(),
            current,
            values,
        })
    }

    fn model_offer(&self, options: &[wire::ConfigOption]) -> Offers {
        let is_effort = |v: &str| v.parse::<Effort>().is_ok();
        Offers {
            model: self.option_offer(options, "model", |_| true),
            level: self.option_offer(options, "thought_level", is_effort),
        }
    }

    async fn handle_permission(
        &mut self,
        id: &Value,
        request: wire::PermissionRequest,
        control: Option<&Control>,
        stream: Option<&mut LiveStream>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let live = stream.is_some();
        let (record, refused) = {
            let safe = |t: &str| !t.is_empty() && self.display_text_is_safe(t);
            let title = request.tool_call.title.clone().filter(|t| safe(t));
            let root = self.tools.as_ref().map(|t| t.workspace.root.as_path());
            let locs = request.tool_call.locations.as_deref();
            let blocked = live && touches_wisp_dir(locs, root, &self.wisp_dirs);
            let picked = if !live {
                None
            } else if blocked {
                pick_reject(&request.options)
            } else {
                pick_allow(&request.options)
            };
            let opt = picked.map(|o| o.option_id.as_str());
            let sent = control.is_some_and(|c| matches!(c.queue_permission(id, opt), Ok(true)));
            let (kind, option) = match picked.filter(|_| sent) {
                Some(o) => (o.kind.as_str(), safe(&o.name).then(|| o.name.clone())),
                None => ("cancelled", None),
            };
            let record = LogEvent::AcpPermission {
                turn: self.running_turn(),
                title,
                kind: kind.to_owned(),
                option,
            };
            (record, !blocked && picked.is_none() && sent)
        };
        self.log(events, record).await;
        if let Some(stream) = stream.filter(|_| refused) {
            let failed = wire::ToolCallUpdate {
                status: Some("failed".to_owned()),
                ..request.tool_call
            };
            self.handle_card(&failed, stream, events).await;
        }
    }

    async fn log_acp_session(
        &mut self,
        session_id: String,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        self.publish_spend(events).await;
        let home = self.secret_check_home();
        let mut logged = false;
        let result = self.with_log_writer(|agent, mut writer| {
            loop {
                let (held, generation) = crate::session::held_with_generation();
                if !crate::tool::display_text_is_safe_with_held(&session_id, home.as_deref(), &held)
                {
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
                    logged = true;
                    break result;
                }
            }
        });
        if logged {
            self.acp_session_id = Some(session_id);
        }
        if let Some(reason) = result.failure {
            emit(events, AgentEvent::LogDisabled { reason }).await;
        }
        logged
    }

    fn agy_instructions(&self) -> Option<String> {
        let block = self.session.instructions.as_deref()?;
        let root = self
            .instructions
            .as_ref()
            .and_then(|s| s.summary.chosen.as_ref());
        unloaded_by_agy(block, root)
    }

    fn stage_input(
        &mut self,
        pending: &mut Pending,
        step: u32,
        supports_images: bool,
    ) -> Vec<wire::PromptBlock> {
        if !supports_images {
            self.withdraw(pending, MODEL_CANT_TAKE, step);
        }
        let lead = self
            .rewind
            .marks
            .last()
            .filter(|mark| pending.opening > 0 && Some(mark.turn) == self.running_turn())
            .map(|mark| mark.lead_offsets())
            .unwrap_or_default();
        let carried = carried_text(&self.history, self.acp_held, &self.lead_blocks());
        let instructions = self
            .acp_needs_instructions
            .then(|| self.agy_instructions())
            .flatten()
            .map(|text| crate::session::read_held().mask(&text));
        let staged = pending
            .user
            .iter()
            .flatten()
            .enumerate()
            .filter(|(index, _)| !lead.contains(index))
            .filter_map(|(_, block)| match block {
                ContentBlock::Text { text } => {
                    let text = text.clone();
                    Some(wire::PromptBlock::Text { text })
                }
                ContentBlock::Image {
                    source: ImageSource::Base64 { media_type, data },
                } if supports_images => Some(wire::PromptBlock::Image {
                    data: data.as_ref().to_owned(),
                    mime_type: media_type.as_str().to_owned(),
                }),
                _ => None,
            });
        instructions
            .into_iter()
            .chain(carried)
            .map(|text| wire::PromptBlock::Text { text })
            .chain(staged)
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
        (replay, in_prompt): (bool, bool),
        offer: Option<&mut Offers>,
        stream: Option<&mut LiveStream>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        use ChunkKind::{Text, Thinking};
        use wire::{ChunkContent, SessionUpdate, TextBlock};

        if replay {
            self.log_update(&update, replay, events).await;
            return;
        }
        let live = stream.filter(|_| in_prompt);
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
            (SessionUpdate::AvailableCommandsUpdate { available_commands }, _) => {
                self.acp_compact = available_commands.iter().any(|c| c.name == COMPACT_NAME);
            }
            (SessionUpdate::UsageUpdate { used, size, .. }, _) if !self.compacting() => {
                self.apply_usage(used, size, events).await;
            }
            (ref update @ SessionUpdate::SessionInfoUpdate { ref title, .. }, _) => {
                if !self.apply_session_info(title.as_deref(), events).await {
                    self.log_update(update, replay, events).await;
                }
            }
            (SessionUpdate::ConfigOptionUpdate { config_options }, _) => {
                self.update_offer(offer, &config_options);
            }
            (other, _) => self.log_update(&other, replay, events).await,
        }
    }

    fn checked_card(&self, info: &wire::ToolCallUpdate) -> (ToolDisplay, Value) {
        let title = info
            .title
            .clone()
            .filter(|t| !t.is_empty() && self.display_text_is_safe(t));
        let display = ToolDisplay {
            action: step_action(info),
            verbs: None,
            target: String::new(),
            output: OutputKind::None,
            view: None,
            title,
            purpose: ToolPurpose::Run,
        };
        let Some(command) = step_command(info) else {
            return (self.step_view(info, display), Value::Null);
        };
        let repeats = |t: &str| t.trim() == command.trim() || t.trim() == first_line(command);
        let title = display.title.clone().filter(|t| !repeats(t));
        let shown = convert::display(command_display(command, title)).unwrap_or(display);
        (shown, json!({"command": command}))
    }

    fn step_view(&self, info: &wire::ToolCallUpdate, mut display: ToolDisplay) -> ToolDisplay {
        let Some(tools) = self.tools.as_ref().filter(|_| file_step(&display.action)) else {
            return display;
        };
        let shown = |raw: &str| {
            let path = shown_path(raw, &tools.workspace);
            self.display_text_is_safe(&path).then_some(path)
        };
        if let Some(path) = step_path(info).and_then(shown) {
            display.target = path;
            display.title = None;
        }
        let diffs: Vec<DiffView> = step_diffs(info)
            .filter_map(|(path, old, new)| diff_view(shown(path), old.unwrap_or_default(), new))
            .collect();
        if !diffs.is_empty() {
            display.view = Some(ToolView::Diff {
                title: None,
                files: diffs,
            });
        }
        display
    }

    async fn handle_card(
        &mut self,
        info: &wire::ToolCallUpdate,
        stream: &mut LiveStream,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        if !self.take_frame(info, stream, events).await {
            return false;
        }
        let id = info.tool_call_id.as_str();
        let opens = stream
            .cards
            .get(id)
            .is_some_and(|card| card.call_id.is_none() && !waits(&card.frame));
        if opens {
            self.open_card(id, stream, events).await;
        }
        if let Some(card) = stream.cards.get_mut(id)
            && let Some(outcome) = card_outcome(&card.frame)
        {
            card.finished = true;
            let exit = step_exit(&card.frame).map(|code| Fact::Exit { code });
            card.facts.extend(exit);
            self.finish_card(card, outcome, events).await;
        }
        true
    }

    async fn take_frame(
        &mut self,
        info: &wire::ToolCallUpdate,
        stream: &mut LiveStream,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        match stream.cards.get_mut(&info.tool_call_id) {
            Some(card) if card.finished => return false,
            Some(card) => patch(&mut card.frame, info),
            None => {
                let card = Card {
                    call_id: None,
                    opened: Instant::now(),
                    finished: false,
                    frame: info.clone(),
                    facts: Vec::new(),
                };
                stream.cards.insert(info.tool_call_id.clone(), card);
            }
        }
        for item in info.content.iter().flatten() {
            if let wire::StepContent::Other(raw) = item {
                let record = unknown_log(UnknownKind::UnknownContent, false, false, None, raw);
                self.log(events, record).await;
            }
        }
        true
    }

    async fn open_card(
        &mut self,
        id: &str,
        stream: &mut LiveStream,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let (block, turn, step) = self.card_slot(stream, events).await;
        stream.opened += 1;
        let call_id = format!("acp-{turn}-{step}-{}", stream.opened);
        let Some(card) = stream.cards.get_mut(id) else {
            return;
        };
        let (display, input) = self.checked_card(&card.frame);
        let folder = step_command(&card.frame).is_some() || file_step(&display.action);
        let cwd = match &self.tools {
            Some(tools) if folder => tools.workspace.shorten(&tools.workspace.root),
            _ => String::new(),
        };
        if let Some(ToolView::Diff { files, .. }) = &display.view {
            let added = files.iter().map(|f| f.added).sum();
            let removed = files.iter().map(|f| f.removed).sum();
            card.facts.push(Fact::Diffstat { added, removed });
        }
        card.call_id = Some(call_id.clone());
        self.emit(
            events,
            AgentEvent::ToolCallRequested {
                step,
                block,
                call_id: call_id.clone(),
                tool: ACP_STEP_TOOL.to_owned(),
                input,
                display,
                refused: false,
            },
        )
        .await;
        self.emit(
            events,
            AgentEvent::ToolCallStarted {
                call_id,
                cwd,
                movable: false,
                file: None,
            },
        )
        .await;
    }

    async fn finish_card(
        &mut self,
        card: &Card,
        outcome: ToolOutcome,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(call_id) = &card.call_id else {
            return;
        };
        let mut sink = OutputSink::detached(call_id.clone());
        if step_command(&card.frame).is_some() || step_action(&card.frame) != ToolAction::Run {
            let raw = step_text(&card.frame);
            let text = match &outcome {
                ToolOutcome::Completed {
                    exit: Some(ExitStatus::Code { code }),
                    ..
                } => strip_command_wrapper(&raw, *code),
                _ => raw.as_str(),
            };
            sink.write(text.as_bytes()).await;
        }
        let mut output = output_view(&sink.finish().await);
        output.file_problem = None;
        self.emit(
            events,
            AgentEvent::ToolCallFinished {
                call_id: call_id.clone(),
                outcome,
                output,
                facts: card.facts.clone(),
                state: None,
                duration_ms: millis(card.opened.elapsed()),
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
        let waiting: Vec<String> = stream
            .cards
            .iter()
            .filter(|(_, card)| card.call_id.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in waiting {
            self.open_card(&id, stream, events).await;
        }
        for running in stream.cards.values_mut().filter(|card| !card.finished) {
            running.finished = true;
            self.finish_card(running, ToolOutcome::Cancelled, events)
                .await;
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

    async fn card_slot(
        &mut self,
        stream: &mut LiveStream,
        events: &mpsc::Sender<AgentEvent>,
    ) -> (usize, u64, u32) {
        self.close_block(stream, events).await;
        let block = stream.next_index;
        stream.next_index += 1;
        let track = self.track();
        (block, track.index, track.step)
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
            *self.acp = Some(acp);
        } else {
            acp.link.stop().await;
            acp.tools.close().await;
            let _ = self.drain_acp(AcpIo::bare(&mut acp.events), events).await;
        }
    }

    #[cfg(unix)]
    async fn serve_tools(
        &mut self,
        launch: &mut acp::Launch,
        events: &mpsc::Sender<AgentEvent>,
    ) -> WispTools {
        let listed = bridge::listed(
            &self.toolbox,
            &self.sent,
            self.hooks.registry.as_deref(),
            |name| self.hidden_mcp_name(name),
        );
        let relay = launch
            .relay
            .clone()
            .or_else(|| own_binary().map(Path::to_path_buf));
        let started = Bridge::start(listed, self.run_dir.as_deref()).await.ok();
        let Some((bridge, entry)) = started.and_then(|bridge| {
            let entry = bridge.entry(relay.as_deref()?)?;
            Some((bridge, entry))
        }) else {
            antigravity_note(events, acp::NOT_REACHED.to_owned()).await;
            return WispTools::default();
        };
        launch.mcp_servers = vec![entry];
        self.wisp_dirs
            .retain(|dir| dir.exists() || !bridge::is_tools_folder(dir));
        let folder = bridge.folder().to_path_buf();
        if !self.wisp_dirs.iter().any(|dir| folder.starts_with(dir)) {
            self.wisp_dirs.push(folder);
        }
        WispTools {
            bridge: Some(bridge),
            watch: Some(launch.reach_limit),
            since: None,
        }
    }

    #[cfg(not(unix))]
    async fn serve_tools(
        &mut self,
        _launch: &mut acp::Launch,
        _events: &mpsc::Sender<AgentEvent>,
    ) -> WispTools {
        WispTools::default()
    }

    #[cfg(unix)]
    pub(super) fn refused_call(
        &self,
        pinned: &crate::tool::ToolEntry,
        input: &Value,
    ) -> Option<String> {
        let name = &pinned.spec().name;
        let offered = self.toolbox.is_enabled(name)
            && self
                .toolbox
                .get(name)
                .is_some_and(|now| std::sync::Arc::ptr_eq(now.tool(), pinned.tool()));
        if !offered {
            return Some(bridge::not_listed(name));
        }
        let barred = bridge::barred(&self.toolbox, self.hooks.registry.as_deref());
        let caller = crate::plugin::caller::Caller::read_only_agent();
        match caller.sync_scope(|| self.forward_call(name, input)) {
            Ok(Some((target, _))) if barred(&target) => Some(bridge::not_listed(&target)),
            _ => None,
        }
    }

    #[cfg(unix)]
    async fn run_bridge_call(
        &mut self,
        mut call: BridgeCall,
        stream: &mut LiveStream,
        prompt: CancellationToken,
        commands: &mut mpsc::Receiver<ClientCommand>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let input = Value::Object(std::mem::take(&mut call.arguments));
        if let Some(text) = self.refused_call(&call.tool, &input) {
            call.answer(&[ContentBlock::Text { text }], true);
            return;
        }
        let (block, turn, step) = self.card_slot(stream, events).await;
        let found = super::FoundCall {
            block,
            id: format!("acp-{turn}-{step}-wisp-{block}"),
            name: std::mem::take(&mut call.name),
            input,
            model_visible: true,
        };
        let model = self.session.model.clone();
        let requested = self.request_calls(step, vec![found], &model, events).await;
        let Some(run) = requested.into_iter().next() else {
            return;
        };
        let stop = prompt.child_token();
        self.call_stop = Some(stop.clone());
        let (result, _) = {
            let mut ran = self.run_call(run, &StopReason::ToolUse, None, &[], commands, events);
            tokio::select! {
                biased;
                done = &mut ran => done,
                () = call.cancel.cancelled() => {
                    stop.cancel();
                    ran.await
                }
            }
        };
        self.call_stop = None;
        if let ContentBlock::ToolResult {
            content, is_error, ..
        } = result
        {
            call.answer(&content, is_error);
        }
        self.drain_deferred(commands, events).await;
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

    async fn end_external_step(&mut self, usage: Option<Usage>, events: &mpsc::Sender<AgentEvent>) {
        let step = self.track().step;
        let model = self.session.model.clone();
        self.end_step(step, usage, &model, &[], false, None, events)
            .await;
    }

    async fn finish_prompt(
        &mut self,
        stop_reason: wire::StopReason,
        usage: Option<Usage>,
        pending: &mut Pending,
        asm: &Assembler,
        events: &mpsc::Sender<AgentEvent>,
    ) -> TurnOutcome {
        let end = withdraw::pending_end(&self.history, pending);
        self.accept_at(end, events).await;
        let had_input = pending.has_payload();
        let opened = self.commit_pending_input(pending, events).await;
        self.acp_held = held_blocks(&self.history);
        let mapped = turn_stop(stop_reason);
        let model = self.session.model.clone();
        let (blocks, content): (Vec<usize>, Vec<ContentBlock>) = if mapped.is_some() {
            asm.indexed_blocks()
                .filter_map(|(i, block)| match block {
                    ContentBlock::Text { text } if !text.is_empty() => Some((i, block.clone())),
                    _ => None,
                })
                .unzip()
        } else {
            (Vec::new(), Vec::new())
        };
        let committed = !content.is_empty();
        if committed {
            let reply = Message {
                role: Role::Assistant,
                content,
            };
            self.history.push(reply.clone());
            self.sync_history();
            self.acp_held = held_blocks(&self.history);
            let positions = Some(StepBlocks {
                step: self.track().step,
                blocks,
            });
            self.commit_record_at(reply, Some(model.clone()), None, positions, events)
                .await;
            self.track().committed_steps += 1;
        } else if had_input {
            let track = self.track();
            let record = LogEvent::InputCommitted {
                turn: track.index,
                step: track.step,
                inputs: Vec::new(),
            };
            self.commit_logged(record, events).await;
        }
        self.log_heard(opened, events).await;
        let Some(stop_reason) = mapped else {
            self.keep_partial(asm);
            self.end_external_step(usage, events).await;
            return self.cancelled();
        };
        self.end_external_step(usage, events).await;
        TurnOutcome::Completed {
            stop_reason,
            model,
            usage: self.track().usage,
            cost: None,
            committed,
            steps: self.track().step,
            tool_calls: self.track().tool_calls,
        }
    }
}

#[cfg(test)]
mod tests {
    use wisp_protocol::{ExitStatus, ImageType};

    use super::*;
    use crate::test_guard::{assistant, text, user};

    #[test]
    fn error_kind_maps_every_acp_error() {
        let exit = Some(ExitStatus::Code { code: 1 });
        for (error, want) in [
            (AcpError::AuthRequired, ErrorKind::Other),
            (AcpError::Stopped(exit), ErrorKind::Other),
            (AcpError::Stopped(None), ErrorKind::Other),
            (AcpError::NotFound, ErrorKind::Other),
            (AcpError::Spawn, ErrorKind::Other),
            (AcpError::UnsupportedVersion(2), ErrorKind::Other),
            (AcpError::MalformedFrame, ErrorKind::InvalidResponse),
            (AcpError::SlowStart, ErrorKind::Timeout),
            (AcpError::Rpc { code: -32005 }, ErrorKind::Server),
            (AcpError::ModelRefused { code: -32602 }, ErrorKind::Server),
        ] {
            assert_eq!(error_kind(&error), want, "{error:?}");
        }
    }

    #[test]
    fn reported_usage_needs_input_and_output_counts() {
        let billing = wisp_protocol::Billing::AntigravityPlan;
        let counted = Usage {
            input_tokens: 9,
            output_tokens: 4,
            cache_creation_input_tokens: 3,
            billing,
            ..Usage::default()
        };
        let partial = serde_json::json!({"outputTokens": 4});
        let mistyped = serde_json::json!({"inputTokens": 9, "outputTokens": "4"});
        let sent = serde_json::json!({"inputTokens": 9, "outputTokens": 4, "cachedWriteTokens": 3});
        for (raw, want) in [
            (None, None),
            (Some(Value::Null), None),
            (Some(Value::from(5)), None),
            (Some(serde_json::json!({})), None),
            (Some(partial), None),
            (Some(mistyped), None),
            (Some(sent), Some(counted)),
        ] {
            assert_eq!(reported_usage(raw.as_ref(), billing), want, "{raw:?}");
        }
    }

    #[test]
    fn carried_text_sends_what_was_typed_and_replied_after_the_mark() {
        let image = ContentBlock::image(ImageType::Png, "aGk=");
        let history = [
            user(vec![text("look"), image]),
            assistant(vec![text("on it"), text(" ")]),
            Message {
                role: Role::System,
                content: vec![text("note")],
            },
            user(vec![text("next")]),
        ];
        let turns = [
            "<user>\nlook\n[image]\n</user>",
            "<assistant>\non it\n</assistant>",
            "<user>\nnext\n</user>",
        ];
        let frame = |body: &str| format!("{CARRIED_OPEN}\n{body}\n{CARRIED_CLOSE}");
        assert_eq!(
            carried_text(&history, 0, &BTreeSet::new()),
            Some(frame(&turns.join("\n")))
        );
        let held = held_blocks(&history);
        assert_eq!(held, 6);
        assert_eq!(
            carried_text(&history, held - 1, &BTreeSet::new()),
            Some(frame(turns[2]))
        );
        assert_eq!(carried_text(&history, held, &BTreeSet::new()), None);
        let secret = "CANARY-carry-result-0123456789abcdef";
        crate::session::register_secrets([secret.to_owned()]);
        let call = ContentBlock::ToolUse {
            id: "c1".to_owned(),
            name: "sample_tool".to_owned(),
            input: serde_json::json!({"command": "ls"}),
        };
        let result = |is_error| ContentBlock::ToolResult {
            tool_use_id: "c1".to_owned(),
            content: vec![text(&format!("a.txt {secret}"))],
            is_error,
        };
        let thought = ContentBlock::Thinking {
            thinking: "plan".to_owned(),
            signature: "sig".to_owned(),
        };
        let worked = [
            user(vec![text("Sent: now"), text("list")]),
            assistant(vec![thought, call.clone()]),
            user(vec![result(false)]),
            assistant(vec![call]),
            user(vec![result(true)]),
        ];
        let shown = crate::session::read_held().mask(&format!("a.txt {secret}"));
        assert!(!shown.contains(secret));
        let called = "<assistant>\n[called sample_tool: {\"command\":\"ls\"}]\n</assistant>";
        let turns = [
            "<user>\nlist\n</user>".to_owned(),
            called.to_owned(),
            format!("<user>\n[result of sample_tool: {shown}]\n</user>"),
            called.to_owned(),
            format!("<user>\n[error from sample_tool: {shown}]\n</user>"),
        ];
        let carried = carried_text(&worked, 0, &BTreeSet::from([(0, 0)]));
        assert_eq!(carried, Some(frame(&turns.join("\n"))));
        assert!(!carried.unwrap_or_default().contains(secret));
    }

    #[test]
    fn agy_gets_every_instruction_file_but_the_project_agents_md_it_loads_itself() {
        let import = "<file scope=\"project\" name=\"NOTES.md\" imported_by=\"AGENTS.md\">\nNotes.\n</file>\n";
        let own = format!(
            "<instructions>\nOpening.\n<file scope=\"project\" name=\"AGENTS.md\">\nRoot.\n</file>\n{import}</instructions>"
        );
        let mut root = SourceInfo {
            scope: Scope::Project,
            name: "AGENTS.md".to_owned(),
            display_path: "AGENTS.md".to_owned(),
            bytes: 6,
            sha256: wisp_instructions::sha256_hex("Root.\n"),
            imported_by: None,
            external: false,
        };
        assert_eq!(
            unloaded_by_agy(&own, Some(&root)),
            Some(format!("<instructions>\nOpening.\n{import}</instructions>"))
        );
        let only = "<instructions>\nOpening.\n<file scope=\"project\" name=\"AGENTS.md\">\nRoot.\n</file>\n</instructions>";
        let preset = "<instructions>\nPreset.\n<file scope=\"preset\" name=\"BRAIN.md\">\nTeach.\n</file>\n</instructions>";
        let extra = "<extra_instructions name=\"autonomous\">\nAuto.\n</extra_instructions>";
        assert_eq!(
            unloaded_by_agy(&format!("{only}\n{preset}"), Some(&root)),
            Some(preset.to_owned())
        );
        assert_eq!(
            unloaded_by_agy(&format!("{extra}\n{only}\n{preset}"), Some(&root)),
            Some(format!("{extra}\n{preset}"))
        );
        assert_eq!(
            unloaded_by_agy(&format!("{extra}\n{only}"), Some(&root)),
            Some(extra.to_owned())
        );
        let whole = Some(own.clone());
        root.scope = Scope::Default;
        assert_eq!(unloaded_by_agy(&own, Some(&root)), whole);
        assert_eq!(unloaded_by_agy(&own, None), whole);
    }

    #[test]
    fn model_offer_flattens_groups_drops_unsafe_and_launch_sets_cancel_limit() {
        let launch = acp::Launch::agy("/workspace/p");
        assert_eq!(launch.cancel_limit, acp::CANCEL_LIMIT);
        let agent = Agent::new(
            crate::agent::testing::Fake::new(Vec::new()),
            crate::agent::default_session(),
        );
        let item = |value: &str, name: &str| wire::ConfigOptionValue {
            value: value.into(),
            name: name.into(),
            description: None,
        };
        let opt = wire::ConfigOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some("model".into()),
            kind: "select".into(),
            current_value: "sk-ant-CANARY0123456789abcdefghijklmn".into(),
            options: vec![
                wire::ConfigChoice::Value(item("model-a", "A")),
                wire::ConfigChoice::Group {
                    group: "g".into(),
                    name: "Group".into(),
                    options: vec![
                        item("sk-ant-CANARY9876543210abcdefghijkl", "Bad"),
                        item("model-b", "B"),
                    ],
                },
            ],
        };
        let level_opt = wire::ConfigOption {
            id: "thought_level".into(),
            name: "Thinking".into(),
            description: None,
            category: Some("thought_level".into()),
            kind: "select".into(),
            current_value: "high".into(),
            options: vec![
                wire::ConfigChoice::Value(item("low", "Low")),
                wire::ConfigChoice::Group {
                    group: "g".into(),
                    name: "Group".into(),
                    options: vec![item("adaptive", "Adaptive"), item("high", "High")],
                },
            ],
        };
        let options = [opt, level_opt];
        let offers = agent.model_offer(&options);
        assert_eq!(offers.levels(), [Effort::Low, Effort::High]);
        let (list, meta) = offers.listed(None).unwrap();
        assert_eq!(list.ids(), ["model-a", "model-b"]);
        assert_eq!(meta.default_model.as_deref(), Some("model-a"));
        let model = offers.model.unwrap();
        assert_eq!((model.id.as_str(), model.current), ("model", None));
        assert_eq!(model.values, ["model-a", "model-b"]);
        let level = offers.level.unwrap();
        assert_eq!(
            (level.id.as_str(), level.current.as_deref()),
            ("thought_level", Some("high"))
        );
        assert_eq!(level.values, ["low", "high"]);
        let mut second = agent.model_offer(&options);
        second.set_current("model", "model-b".into());
        let (_, meta) = second.listed(None).unwrap();
        assert_eq!(meta.default_model.as_deref(), Some("model-b"));
        let previous = ModelList::from_offer(["model-a".to_owned()], &[Effort::Xhigh]).unwrap();
        let (list, _) = second.listed(Some(&previous)).unwrap();
        assert_eq!(list.find("model-a").unwrap().levels(), [Effort::Xhigh]);
        assert_eq!(list.find("model-b").unwrap().levels(), second.levels());
    }

    #[tokio::test]
    async fn replayed_update_during_live_prompt_logs_replay_without_showing_or_committing() {
        let store = crate::session::MemoryStore::default();
        let log = crate::session::SessionLog::new(Box::new(store.clone()), "s1");
        let mut agent = Agent::new(
            crate::agent::testing::Fake::new(Vec::new()),
            crate::agent::default_session(),
        )
        .with_log(log, crate::test_guard::log_context());
        let (tx, mut rx) = mpsc::channel(8);
        let mut stream = LiveStream::default();
        let update = wire::SessionUpdate::AgentMessageChunk {
            content: wire::ChunkContent::Text(wire::TextBlock::Text {
                text: "replayed".into(),
            }),
        };
        agent
            .map_update(update, (true, true), None, Some(&mut stream), &tx)
            .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(stream.asm.blocks().count(), 0);
        assert!(agent.history().is_empty());
        let logged = crate::test_guard::log_events(&store);
        assert!(matches!(
            logged.as_slice(),
            [LogEvent::AcpUnknown(r)] if r.kind == UnknownKind::UnknownUpdate && r.replay
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handle_acp_permission_gate_allows_only_a_live_non_cancelling_turn() {
        let store = crate::session::MemoryStore::default();
        let log = crate::session::SessionLog::new(Box::new(store.clone()), "s1");
        let mut agent = Agent::new(
            crate::agent::testing::Fake::new(Vec::new()),
            crate::agent::default_session(),
        )
        .with_log(log, crate::test_guard::log_context());
        let (tx, mut rx) = mpsc::channel(8);
        let allow = serde_json::json!({"outcome": "selected", "optionId": "allow-once"});
        let cancel = serde_json::json!({"outcome": "cancelled"});
        for (modes, want) in [
            ([Some((false, true)), Some((true, true))], [&allow, &cancel]),
            ([Some((false, false)), None], [&cancel, &cancel]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("acp-scenario"), "perm-busy").unwrap();
            let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
            let launch = crate::test_guard::external_launch(dir.path());
            let mut link = Link::start(launch, acp::process_env, acp_tx).await.unwrap();
            link.open(None).await.unwrap();
            let control = link.control();
            let mut prompt =
                Box::pin(link.prompt(vec![wire::PromptBlock::Text { text: "go".into() }]));
            let mut asks = Vec::new();
            while asks.len() < 2 {
                tokio::select! {
                    biased;
                    _ = &mut prompt => panic!("prompt ended before two asks"),
                    ev = acp_rx.recv() => if let ev @ acp::Event::Permission { .. } = ev.unwrap() {
                        asks.push(ev);
                    }
                }
            }
            for (ev, mode) in asks.into_iter().zip(modes) {
                let mut stream = LiveStream {
                    cancelling: matches!(mode, Some((true, _))),
                    ..LiveStream::default()
                };
                let arg = mode.map(|(_, active)| (&mut stream, active));
                agent.handle_acp(ev, Some(&control), None, arg, &tx).await;
            }
            prompt.await.unwrap();
            link.close().await;
            let frames = crate::test_guard::acp_received(dir.path());
            for (id, expected) in ["busy-1", "busy-2"].into_iter().zip(want) {
                let mut replies = frames
                    .iter()
                    .filter(|f| f["id"] == id && f.get("result").is_some());
                let got = &replies.next().unwrap()["result"]["outcome"];
                assert_eq!(got, expected, "{id}");
                assert!(replies.next().is_none(), "{id}");
            }
        }
        assert!(rx.try_recv().is_err());
        let want = |title: &str, kind: &str, option: Option<&str>| LogEvent::AcpPermission {
            turn: None,
            title: Some(title.into()),
            kind: kind.into(),
            option: option.map(str::to_owned),
        };
        assert_eq!(
            crate::test_guard::log_events(&store),
            [
                want("First command", "allow_once", Some("Allow once")),
                want("Second command", "cancelled", None),
                want("First command", "cancelled", None),
                want("Second command", "cancelled", None),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn path_in_dirs_and_touches_wisp_dir_cover_symlinks_relatives_and_parents() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let chat = root.join("chat");
        let config = root.join("config");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let keys = config.join("keys");
        std::fs::write(&keys, "k").unwrap();
        let ok = chat.join("ok");
        std::fs::write(&ok, "ok").unwrap();
        let link = chat.join("link");
        symlink(&keys, &link).unwrap();
        let cfglink = root.join("cfglink");
        symlink(&config, &cfglink).unwrap();

        let dirs = [config.clone()];
        let str_of = |p: &Path| p.to_str().unwrap().to_owned();
        let trailing = format!("{}/", config.display());
        let missing = config.join("missing");
        let via_cfglink = cfglink.join("keys");
        for inside in [
            str_of(&keys),
            "link".to_owned(),
            str_of(&link),
            "../config/keys".to_owned(),
            str_of(&via_cfglink),
            trailing,
            str_of(&config),
            str_of(&missing),
            str_of(&root),
        ] {
            assert!(path_in_dirs(&inside, Some(&chat), &dirs), "{inside}");
        }
        assert!(!path_in_dirs(&str_of(&ok), Some(&chat), &dirs));

        let locs = [
            serde_json::json!({"line": 1}),
            serde_json::json!({"path": str_of(&ok)}),
            serde_json::json!({"path": str_of(&keys)}),
        ];
        assert!(touches_wisp_dir(Some(&locs), Some(&chat), &dirs));
        assert!(!touches_wisp_dir(Some(&locs[..2]), Some(&chat), &dirs));
        assert!(!touches_wisp_dir(Some(&locs), Some(&chat), &[]));

        let mut workspace = Workspace {
            root: chat.clone(),
            home: Some(root.clone()),
            temp: root.clone(),
        };
        assert_eq!(shown_path(&str_of(&ok), &workspace), "ok");
        assert_eq!(shown_path("sub/../ok", &workspace), "ok");
        assert_eq!(shown_path(&str_of(&chat), &workspace), ".");
        assert_eq!(shown_path("../config/keys", &workspace), "~/config/keys");
        assert_eq!(shown_path("/etc/hosts", &workspace), "/etc/hosts");
        workspace.home = None;
        assert_eq!(shown_path(&str_of(&keys), &workspace), str_of(&keys));
    }

    #[test]
    fn strip_command_wrapper_strips_only_the_anchored_exact_form() {
        let wrapped = "Command exited with code 0.\n\nCommand output:\n";
        let smoke = format!("{wrapped}smoke-ok");
        let blank = format!("{wrapped}\nblank");
        let inner = format!("{wrapped}inner");
        let double = format!("{wrapped}{inner}");
        let later = format!("first\n{wrapped}smoke-ok");
        assert_eq!(strip_command_wrapper(&smoke, 0), "smoke-ok");
        assert_eq!(strip_command_wrapper(wrapped, 0), "");
        assert_eq!(
            strip_command_wrapper("Command exited with code 2.\n\nCommand output:", 2),
            ""
        );
        assert_eq!(strip_command_wrapper(&blank, 0), "\nblank");
        assert_eq!(strip_command_wrapper(&double, 0), inner.as_str());
        for raw in [
            "Command exited with code 0.\nCommand output:\nsmoke-ok",
            "Command exited with code 0.\n\nCommand output: smoke-ok",
            "Command exited with code 1.\n\nCommand output:\nsmoke-ok",
            later.as_str(),
        ] {
            assert_eq!(strip_command_wrapper(raw, 0), raw);
        }
        for (kind, raw_output) in [
            ("read", Some(json!({"exit_code": 0}))),
            ("execute", None),
            ("execute", Some(json!({}))),
        ] {
            let frame = wire::ToolCallUpdate {
                tool_call_id: "c1".into(),
                title: None,
                kind: Some(kind.into()),
                status: Some("completed".into()),
                content: None,
                locations: None,
                raw_input: Some(json!({"CommandLine": "echo hi"})),
                raw_output,
            };
            assert_eq!(
                card_outcome(&frame),
                Some(ToolOutcome::Completed {
                    is_error: false,
                    exit: None,
                })
            );
        }
    }
}
