use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use wisp_plugin_api::host::{SecretAsk, SecretEnd, SecretRefusal};
use wisp_plugin_api::questions::{
    self as api_questions, AttachPosted, OpenBox, OpenPrompt, Prompt, SecretOpen, SecretPosted,
    Withdrawn,
};
use wisp_plugin_api::tools::BoxEnd;
use wisp_protocol::log::{LogEvent, LogRecord, LoggedProcessBox, ProcessBoxKind};
use wisp_protocol::{
    AgentEvent, Answer, AttachRequestEnd, Ends, ImageData, InputId, MailFrom, MailId, MailKind,
    Question, QuestionEnd, RejectKind, Secret, SecretRequestEnd, answer_refusal, check_answers,
    check_secret, report_refusal, secret_refusal,
};
use wisp_tool_text::jobs;
use wisp_tool_text::prompts::PROMPT_LIMIT_MS;

use super::Agent;
use crate::call::user::ScreenReport;
use crate::jobs::JobRef;
use crate::plugin::convert;
use crate::tool::{AskReply, AskRequest, SecretReply, ToolEntry};

const QUESTION_LETTER_PREFIX: &str = "wisp-question-";

pub(super) const ASK_LIMIT: Duration = Duration::from_millis(PROMPT_LIMIT_MS);

#[derive(Debug, Clone, Copy)]
pub(super) struct Asked {
    since: u64,
    until: tokio::time::Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PostedState {
    Open,
    Ending(Option<InputId>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Posted {
    pub(crate) call_id: String,
    pub(crate) questions: Vec<Question>,
    pub(crate) state: PostedState,
}

impl Posted {
    pub(crate) fn is_open(&self) -> bool {
        self.state == PostedState::Open
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PostedFold {
    asking: Option<(String, Vec<Question>)>,
    posted: Option<Posted>,
    opening: Option<(u64, InputId)>,
}

impl PostedFold {
    pub(crate) fn see(&mut self, event: &LogEvent) -> bool {
        match event {
            LogEvent::QuestionAsked {
                call_id, questions, ..
            } => {
                if let Some(posted) = &mut self.posted
                    && posted.call_id == *call_id
                {
                    posted.questions.clone_from(questions);
                    posted.state = PostedState::Open;
                    self.opening = None;
                } else {
                    self.asking = Some((call_id.clone(), questions.clone()));
                }
            }
            LogEvent::ToolCallFinished { call_id, .. } => {
                if let Some((id, questions)) = self.asking.take_if(|(id, _)| id == call_id) {
                    self.posted = Some(Posted {
                        call_id: id,
                        questions,
                        state: PostedState::Open,
                    });
                    self.opening = None;
                }
            }
            LogEvent::QuestionClosed { call_id, how, .. } => {
                if self.asking.take_if(|(id, _)| id == call_id).is_some() {
                    return false;
                }
                if let Some(posted) = &mut self.posted
                    && posted.call_id == *call_id
                {
                    self.opening = None;
                    match how {
                        QuestionEnd::Answered { .. } | QuestionEnd::Stopped => {
                            posted.state = PostedState::Ending(None);
                        }
                        QuestionEnd::Withdrawn
                        | QuestionEnd::MessageInstead
                        | QuestionEnd::Interrupted => {
                            self.posted = None;
                        }
                    }
                }
            }
            LogEvent::InputAccepted {
                id,
                from: Some(from),
                ..
            } if from.kind == MailKind::Question => {
                if let Some(posted) = &mut self.posted
                    && posted.state == PostedState::Ending(None)
                    && from.mail.0 == posted.call_id
                {
                    posted.state = PostedState::Ending(Some(id.clone()));
                    return true;
                }
            }
            LogEvent::TurnStarted { turn, inputs, .. } => {
                self.opening = self.posted.as_ref().and_then(|posted| {
                    let PostedState::Ending(Some(letter)) = &posted.state else {
                        return None;
                    };
                    inputs
                        .iter()
                        .any(|i| &i.id == letter)
                        .then(|| (*turn, letter.clone()))
                });
            }
            LogEvent::MessageCommitted { turn, .. } => {
                if let Some((_, letter)) = self.opening.take_if(|(t, _)| t == turn)
                    && self.posted.as_ref().is_some_and(
                        |p| matches!(&p.state, PostedState::Ending(Some(id)) if *id == letter),
                    )
                {
                    self.posted = None;
                }
            }
            LogEvent::TurnEnded { .. } => {
                self.opening = None;
            }
            LogEvent::InputCommitted { inputs, .. } => {
                if let Some(posted) = &self.posted
                    && let PostedState::Ending(Some(letter)) = &posted.state
                    && inputs.iter().any(|i| &i.id == letter)
                {
                    self.posted = None;
                    self.opening = None;
                }
            }
            _ => {}
        }
        false
    }

    pub(crate) fn posted(&self) -> Option<Posted> {
        self.posted.clone()
    }
}

#[derive(Debug)]
pub(super) struct OpenQuestion {
    pub(super) call_id: String,
    questions: Vec<Question>,
    reply: oneshot::Sender<AskReply>,
    asked: Asked,
}

#[derive(Debug)]
pub(super) struct OpenReport {
    call_id: String,
    reply: oneshot::Sender<ScreenReport>,
}

#[derive(Debug)]
pub(super) struct OpenSecret {
    call_id: String,
    reply: oneshot::Sender<SecretReply>,
    asked: Asked,
    opened: Box<AgentEvent>,
}

#[derive(Default)]
pub(crate) struct ProcessBoxFold {
    open: Option<(LoggedProcessBox, bool)>,
    physical_posted: PostedFold,
}

impl ProcessBoxFold {
    pub(crate) fn drops_letter(&mut self, event: &LogEvent, masked: bool) -> bool {
        if self.physical_posted.see(event) {
            return false;
        }
        match event {
            LogEvent::ProcessBoxOpened(open) => self.open = Some((open.clone(), masked)),
            LogEvent::ProcessBoxWithdrawn { call_id } => {
                self.open.take_if(|(open, _)| &open.call_id == call_id);
            }
            LogEvent::InputAccepted {
                from: Some(from), ..
            } if from.kind == MailKind::Question => {
                return self
                    .open
                    .take_if(|(open, _)| open.call_id == from.mail.0)
                    .is_some_and(|(_, masked)| masked);
            }
            _ => {}
        }
        false
    }

    pub(crate) fn open(self) -> Option<LoggedProcessBox> {
        self.open
            .filter(|(_, masked)| !masked)
            .map(|(open, _)| open)
    }
}

fn process_box_interrupted(kind: ProcessBoxKind, process: u32) -> String {
    match kind {
        ProcessBoxKind::Secret => jobs::secret_interrupted(process),
        ProcessBoxKind::Attach => jobs::attach_interrupted(process),
    }
}

#[derive(Debug)]
struct BoxCall {
    plugin: String,
    tool: String,
    input: Value,
}

impl BoxCall {
    fn new((tool, input): (&ToolEntry, &Value)) -> Self {
        Self {
            plugin: tool.tool().id().to_owned(),
            tool: tool.spec().name.clone(),
            input: input.clone(),
        }
    }
}

#[derive(Debug)]
pub(super) struct ProcessBox {
    kind: ProcessBoxKind,
    call_id: String,
    id: u32,
    name: String,
    end_input: bool,
    asked: Option<Asked>,
    opened: Box<AgentEvent>,
    waiter: Option<oneshot::Sender<AskReply>>,
    opener: Option<BoxCall>,
}

impl ProcessBox {
    fn prompt(&self) -> Prompt {
        match self.kind {
            ProcessBoxKind::Secret => Prompt::Secret,
            ProcessBoxKind::Attach => Prompt::Attach,
        }
    }

    fn open_box(&self) -> OpenBox {
        match self.kind {
            ProcessBoxKind::Attach => OpenBox::Attach(self.id),
            ProcessBoxKind::Secret => OpenBox::Secret(SecretOpen {
                name: self.name.clone(),
                process: self.id,
            }),
        }
    }
}

fn attach_reply(how: AttachRequestEnd, typed: bool) -> Option<AskReply> {
    match how {
        AttachRequestEnd::Typed => Some(AskReply::Attached { typed: true }),
        AttachRequestEnd::AttachedOnly => Some(AskReply::Attached { typed: false }),
        AttachRequestEnd::Declined => Some(AskReply::Declined),
        AttachRequestEnd::ProcessEnded => Some(AskReply::ProcessEnded { typed }),
        _ => None,
    }
}

fn attach_end(how: SecretRequestEnd) -> AttachRequestEnd {
    match how {
        SecretRequestEnd::ProcessEnded => AttachRequestEnd::ProcessEnded,
        SecretRequestEnd::Withdrawn => AttachRequestEnd::Withdrawn,
        SecretRequestEnd::Expired => AttachRequestEnd::Expired,
        SecretRequestEnd::WindowGone => AttachRequestEnd::WindowGone,
        SecretRequestEnd::Interrupted => AttachRequestEnd::Interrupted,
        SecretRequestEnd::Stopped | SecretRequestEnd::Entered | SecretRequestEnd::NotTyped => {
            AttachRequestEnd::Stopped
        }
    }
}

impl Agent {
    pub(super) async fn open_request(
        &mut self,
        call_id: &str,
        opener: (&ToolEntry, &Value),
        request: AskRequest,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if !self.screen && request.needs_a_screen() {
            request.unavailable();
            return;
        }
        match request {
            AskRequest::Report { reply } => {
                let call_id = call_id.to_owned();
                self.screen_report = Some(OpenReport { call_id, reply });
            }
            AskRequest::Post { questions, reply } => {
                self.open_posted(call_id, questions, reply, events).await;
            }
            AskRequest::PostSecret { ask, reply } => {
                self.open_post_secret(call_id, opener, ask, reply, events)
                    .await;
            }
            AskRequest::PostAttach {
                process,
                reason,
                reply,
            } => {
                self.open_post_attach(call_id, opener, process, reason, reply, events)
                    .await;
            }
            AskRequest::Withdraw {
                prompt: Prompt::Questions,
                reply,
                ..
            } => {
                self.withdraw_posted(reply, events).await;
            }
            AskRequest::Withdraw {
                prompt,
                process,
                reply,
            } => {
                self.withdraw_box((prompt, process), reply, events).await;
            }
            AskRequest::Secret { reply, .. }
                if self.request_open() || self.process_box.is_some() =>
            {
                let _ = reply.send(SecretReply::Busy);
            }
            AskRequest::Attach { reply, .. } if self.process_box.is_some() => {
                let _ = reply.send(AskReply::Unavailable);
            }
            request if self.request_open() => request.unavailable(),
            AskRequest::Questions { questions, reply } => {
                self.open_question(call_id, questions, reply, events).await;
            }
            AskRequest::Attach { id, reason, reply } => {
                self.open_attach(call_id, id, reason, Some(reply), None, events)
                    .await;
            }
            AskRequest::Secret {
                destination,
                asked_by,
                name,
                reason,
                show,
                reply,
            } => {
                let opened = Box::new(AgentEvent::SecretRequested {
                    call_id: call_id.to_owned(),
                    id: None,
                    asked_by,
                    destination: Some(destination),
                    name,
                    reason,
                    show,
                });
                self.emit(events, (*opened).clone()).await;
                self.secret_request = Some(OpenSecret {
                    call_id: call_id.to_owned(),
                    reply,
                    asked: self.asked_now(),
                    opened,
                });
            }
        }
    }

    async fn open_post_secret(
        &mut self,
        call_id: &str,
        opener: (&ToolEntry, &Value),
        ask: SecretAsk,
        reply: oneshot::Sender<SecretPosted>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if let Some(busy) = self.step_in_busy() {
            let _ = reply.send(SecretPosted::Busy(busy));
            return;
        }
        let opened = Box::new(AgentEvent::SecretRequested {
            call_id: call_id.to_owned(),
            id: Some(ask.process),
            asked_by: None,
            destination: None,
            name: ask.name.clone(),
            reason: ask.reason,
            show: Ends {
                start: ask.show_start,
                end: ask.show_end,
            },
        });
        let open = Box::new(ProcessBox {
            kind: ProcessBoxKind::Secret,
            call_id: call_id.to_owned(),
            id: ask.process,
            name: ask.name,
            end_input: ask.end_input,
            asked: None,
            opened,
            waiter: None,
            opener: Some(BoxCall::new(opener)),
        });
        self.publish_process_box(open, events).await;
        let _ = reply.send(SecretPosted::Open);
        if !self.mark_asked(ask.process) {
            self.close_box(SecretRequestEnd::ProcessEnded, None, events)
                .await;
        }
    }

    fn step_in_busy(&self) -> Option<Option<OpenBox>> {
        match &self.process_box {
            Some(open) if open.waiter.is_some() => Some(None),
            Some(open) => Some(Some(open.open_box())),
            None => self.secret_request.is_some().then_some(None),
        }
    }

    async fn open_post_attach(
        &mut self,
        call_id: &str,
        opener: (&ToolEntry, &Value),
        process: u32,
        reason: String,
        reply: oneshot::Sender<AttachPosted>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if let Some(busy) = self.step_in_busy() {
            let _ = reply.send(AttachPosted::Busy(busy));
            return;
        }
        self.open_attach(
            call_id,
            process,
            reason,
            None,
            Some(BoxCall::new(opener)),
            events,
        )
        .await;
        let _ = reply.send(AttachPosted::Open);
    }

    async fn withdraw_box(
        &mut self,
        (prompt, process): (Prompt, Option<u32>),
        reply: oneshot::Sender<Withdrawn>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let open = self.process_box.as_ref().is_some_and(|open| {
            open.prompt() == prompt
                && open.waiter.is_none()
                && process.is_none_or(|process| process == open.id)
        });
        let withdrawn = if !open {
            Withdrawn::NothingOpen
        } else if self.attached_to_request() {
            Withdrawn::UserTyping
        } else {
            self.close_box(SecretRequestEnd::Withdrawn, None, events)
                .await;
            Withdrawn::Done
        };
        let _ = reply.send(withdrawn);
    }

    pub(super) async fn withdraw_dropped_box(
        &mut self,
        turn: u64,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if self.process_box.as_ref().is_some_and(|open| {
            self.rewind
                .box_turns
                .get(&open.call_id)
                .is_none_or(|n| *n >= turn)
        }) {
            self.close_box(SecretRequestEnd::Withdrawn, None, events)
                .await;
        }
    }

    pub(super) fn boxed_process(&self) -> Option<u32> {
        self.process_box.as_ref().map(|open| open.id)
    }

    pub(super) async fn close_box(
        &mut self,
        how: SecretRequestEnd,
        refusal: Option<SecretRefusal>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if how == SecretRequestEnd::Withdrawn
            && let Some(open) = self
                .process_box
                .as_ref()
                .filter(|open| open.waiter.is_none())
        {
            let call_id = open.call_id.clone();
            Box::pin(self.log_box_without_letter(&call_id, events)).await;
        }
        if self.attach_requested().is_some() {
            self.close_attach(attach_end(how), false, events).await;
            return;
        }
        let Some(open) = self.process_box.take() else {
            return;
        };
        self.unmark_asked(open.id);
        let event = AgentEvent::SecretRequestClosed {
            call_id: open.call_id.clone(),
            how,
        };
        self.emit(events, event).await;
        let wake = matches!(
            how,
            SecretRequestEnd::Entered | SecretRequestEnd::NotTyped | SecretRequestEnd::Expired
        );
        if how == SecretRequestEnd::Interrupted {
            let text = process_box_interrupted(open.kind, open.id);
            Box::pin(self.question_letter(&open.call_id, text, false, events)).await;
        } else {
            Box::pin(self.box_letter(&open, convert::secret_box_end(how, refusal), wake, events))
                .await;
        }
    }

    async fn type_box(&mut self, line: Secret, events: &mpsc::Sender<AgentEvent>) {
        let Some(open) = &self.process_box else {
            return;
        };
        let job = JobRef::numbered(&self.processes, open.id);
        let (how, refusal) = match job.write_secret(&line, open.end_input).await {
            SecretEnd::Typed => (SecretRequestEnd::Entered, None),
            SecretEnd::ProcessEnded => (SecretRequestEnd::ProcessEnded, None),
            SecretEnd::Refused(refusal) => (SecretRequestEnd::NotTyped, Some(refusal)),
            SecretEnd::Unavailable | SecretEnd::Stopped | SecretEnd::Failed => {
                (SecretRequestEnd::NotTyped, None)
            }
        };
        self.close_box(how, refusal, events).await;
    }

    pub(super) async fn screen_report(
        &mut self,
        call_id: String,
        report: serde_json::Value,
        images: Vec<ImageData>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        match self.screen_report.take_if(|open| open.call_id == call_id) {
            Some(open) => {
                let _ = open.reply.send(ScreenReport { report, images });
            }
            None => {
                let reason = report_refusal(&call_id);
                self.refuse(None, RejectKind::UnknownId, reason, events)
                    .await;
            }
        }
    }

    async fn publish_process_box(
        &mut self,
        mut open: Box<ProcessBox>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if open.waiter.is_none() {
            self.rewind
                .box_turns
                .insert(open.call_id.clone(), self.turns);
            let event = LogEvent::ProcessBoxOpened(LoggedProcessBox {
                call_id: open.call_id.clone(),
                kind: open.kind,
                process: open.id,
            });
            self.log(events, event).await;
            self.sync_log(events).await;
        }
        self.emit(events, (*open.opened).clone()).await;
        open.asked = Some(self.asked_now());
        self.process_box = Some(open);
    }

    async fn open_attach(
        &mut self,
        call_id: &str,
        id: u32,
        reason: String,
        waiter: Option<oneshot::Sender<AskReply>>,
        opener: Option<BoxCall>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let opened = Box::new(AgentEvent::AttachRequested {
            call_id: call_id.to_owned(),
            id,
            reason,
        });
        let open = Box::new(ProcessBox {
            kind: ProcessBoxKind::Attach,
            call_id: call_id.to_owned(),
            id,
            name: String::new(),
            end_input: false,
            asked: None,
            opened,
            waiter,
            opener,
        });
        self.publish_process_box(open, events).await;
        if !self.mark_asked(id) {
            self.close_attach(AttachRequestEnd::ProcessEnded, false, events)
                .await;
        }
    }

    fn mark_asked(&self, id: u32) -> bool {
        let handle = self.processes.handle(id);
        if let Some(handle) = &handle {
            handle.state.set_asked(true);
        }
        handle.is_some_and(|h| h.state.is_running())
    }

    fn unmark_asked(&self, id: u32) {
        if let Some(handle) = self.processes.handle(id) {
            handle.state.set_asked(false);
        }
    }

    pub(super) fn attach_requested(&self) -> Option<u32> {
        self.process_box
            .as_ref()
            .filter(|open| open.kind == ProcessBoxKind::Attach)
            .map(|open| open.id)
    }

    pub(super) async fn close_attach(
        &mut self,
        how: AttachRequestEnd,
        typed: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(open) = self
            .process_box
            .take_if(|open| open.kind == ProcessBoxKind::Attach)
        else {
            return;
        };
        let reply = attach_reply(how, typed);
        self.end_attach(*open, how, typed, reply, events).await;
    }

    async fn end_attach(
        &mut self,
        open: ProcessBox,
        how: AttachRequestEnd,
        typed: bool,
        reply: Option<AskReply>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        self.unmark_asked(open.id);
        let event = AgentEvent::AttachRequestClosed {
            call_id: open.call_id.clone(),
            how,
        };
        self.emit(events, event).await;
        if let Some(waiter) = open.waiter {
            if let Some(reply) = reply {
                let _ = waiter.send(reply);
            }
            return;
        }
        let wake = matches!(
            how,
            AttachRequestEnd::Typed
                | AttachRequestEnd::AttachedOnly
                | AttachRequestEnd::Declined
                | AttachRequestEnd::Expired
        );
        if how == AttachRequestEnd::Interrupted {
            let text = process_box_interrupted(open.kind, open.id);
            Box::pin(self.question_letter(&open.call_id, text, false, events)).await;
        } else {
            Box::pin(self.box_letter(&open, convert::attach_box_end(how, typed), wake, events))
                .await;
        }
    }

    async fn box_letter(
        &mut self,
        open: &ProcessBox,
        end: Option<BoxEnd>,
        wake: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let (Some(opener), Some(end)) = (&open.opener, end) else {
            return;
        };
        if !self.plugin_off(&opener.plugin)
            && self.toolbox.is_enabled(&opener.tool)
            && let Some(tool) = self.runnable_tool(&opener.tool)
            && tool.tool().id() == opener.plugin
            && let Some(text) = tool.box_letter(&opener.input, end).await
        {
            self.question_letter(&open.call_id, text, wake, events)
                .await;
        } else {
            self.log_box_without_letter(&open.call_id, events).await;
        }
    }

    async fn log_box_without_letter(&mut self, call_id: &str, events: &mpsc::Sender<AgentEvent>) {
        let event = LogEvent::ProcessBoxWithdrawn {
            call_id: call_id.to_owned(),
        };
        self.log(events, event).await;
        self.sync_log(events).await;
    }

    pub(super) async fn decline_attach(
        &mut self,
        call_id: String,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if self
            .process_box
            .as_ref()
            .is_some_and(|open| open.kind == ProcessBoxKind::Attach && open.call_id == call_id)
        {
            self.close_attach(AttachRequestEnd::Declined, false, events)
                .await;
            return;
        }
        let kind = RejectKind::NoAttachRequest;
        let text = super::inbox::reason(&kind, &call_id);
        self.refuse(None, kind, text, events).await;
    }

    pub(super) async fn close_secret(
        &mut self,
        how: SecretRequestEnd,
        secret: Option<Secret>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(open) = self.secret_request.take() else {
            return;
        };
        let reply = match how {
            SecretRequestEnd::Entered => secret.map(SecretReply::Entered),
            _ => None,
        };
        let event = AgentEvent::SecretRequestClosed {
            call_id: open.call_id,
            how,
        };
        self.emit(events, event).await;
        if let Some(reply) = reply {
            let _ = open.reply.send(reply);
        }
    }

    pub(super) async fn secret_command(
        &mut self,
        call_id: String,
        value: Secret,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let to_box = self
            .process_box
            .as_ref()
            .is_some_and(|open| open.kind == ProcessBoxKind::Secret && open.call_id == call_id);
        let known = to_box
            || self
                .secret_request
                .as_ref()
                .is_some_and(|open| open.call_id == call_id);
        let line = if known {
            check_secret(value.expose())
                .map(Secret::new)
                .map_err(|_| RejectKind::BadAnswer)
        } else {
            Err(RejectKind::UnknownId)
        };
        match line {
            Ok(line) if to_box => self.type_box(line, events).await,
            Ok(line) => {
                self.close_secret(SecretRequestEnd::Entered, Some(line), events)
                    .await;
            }
            Err(kind) => {
                let reason = secret_refusal(&kind, &call_id);
                self.refuse(None, kind, reason, events).await;
            }
        }
    }

    fn attached_to_request(&self) -> bool {
        self.attach_requested()
            .is_some_and(|id| self.attachment.as_ref().is_some_and(|a| a.id == id))
    }

    fn asked_now(&self) -> Asked {
        Asked {
            since: self.inbox.next_arrival(),
            until: tokio::time::Instant::now() + ASK_LIMIT,
        }
    }

    fn timed_boxes(&self) -> [Option<Asked>; 3] {
        [
            self.question.as_ref().map(|open| open.asked),
            self.secret_request.as_ref().map(|open| open.asked),
            self.process_box
                .as_ref()
                .filter(|_| !self.attached_to_request())
                .and_then(|open| open.asked),
        ]
    }

    pub(super) fn ask_deadline(&self) -> Option<tokio::time::Instant> {
        self.timed_boxes()
            .into_iter()
            .flatten()
            .map(|asked| asked.until)
            .min()
    }

    pub(super) async fn time_up(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let now = tokio::time::Instant::now();
        let [question, secret, boxed] = self
            .timed_boxes()
            .map(|asked| asked.is_some_and(|asked| asked.until <= now));
        if question {
            self.end_question(QuestionEnd::Stopped, Some(AskReply::Expired), events)
                .await;
        }
        if secret {
            self.close_secret(SecretRequestEnd::Stopped, None, events)
                .await;
        }
        if boxed {
            self.close_box(SecretRequestEnd::Expired, None, events)
                .await;
        }
    }

    pub(super) async fn message_instead(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let [question, secret, boxed] = self
            .timed_boxes()
            .map(|asked| asked.is_some_and(|asked| self.inbox.arrived_since(asked.since)));
        if question {
            self.close_question(QuestionEnd::MessageInstead, events)
                .await;
        }
        if secret {
            self.close_secret(SecretRequestEnd::Stopped, None, events)
                .await;
        }
        if boxed && let Some(open) = self.process_box.take_if(|open| open.waiter.is_some()) {
            let reply = Some(AskReply::MessageInstead);
            self.end_attach(*open, AttachRequestEnd::Stopped, false, reply, events)
                .await;
        }
    }

    pub(super) fn open_box_events(&self) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        if let Some(open) = &self.question {
            events.push(AgentEvent::QuestionAsked {
                call_id: open.call_id.clone(),
                questions: open.questions.clone(),
            });
        }
        if let Some(open) = &self.secret_request {
            events.push((*open.opened).clone());
        }
        if let Some(open) = &self.process_box {
            events.push((*open.opened).clone());
        }
        events
    }

    pub(super) fn open_prompts(&self) -> Vec<OpenPrompt> {
        let posted = self.posted.as_ref().filter(|posted| posted.is_open());
        let questions = posted.map(|open| OpenPrompt {
            prompt: Prompt::Questions,
            call_id: open.call_id.clone(),
            process: None,
            title: open
                .questions
                .iter()
                .map(|question| question.header.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        });
        let boxed = self.process_box.as_ref().map(|open| OpenPrompt {
            prompt: open.prompt(),
            call_id: open.call_id.clone(),
            process: Some(open.id),
            title: open.name.clone(),
        });
        questions.into_iter().chain(boxed).collect()
    }

    pub(super) fn request_open(&self) -> bool {
        self.question.is_some() || self.secret_request.is_some()
    }

    pub(super) fn can_open_question(&self) -> bool {
        self.screen
            && !self.request_open()
            && self.process_box.is_none()
            && !self.posted.as_ref().is_some_and(Posted::is_open)
    }

    pub(super) async fn stop_requests(&mut self, events: &mpsc::Sender<AgentEvent>) {
        self.screen_report = None;
        self.close_question(QuestionEnd::Stopped, events).await;
        self.close_secret(SecretRequestEnd::Stopped, None, events)
            .await;
        if self
            .process_box
            .as_ref()
            .is_some_and(|open| open.waiter.is_some())
        {
            self.close_box(SecretRequestEnd::Stopped, None, events)
                .await;
        }
    }

    pub(super) async fn ask_logged(
        &mut self,
        turn: u64,
        call_id: &str,
        questions: Vec<Question>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let event = AgentEvent::QuestionAsked {
            call_id: call_id.to_owned(),
            questions,
        };
        let seq = self.log_event(events, &event, Some(turn)).await;
        self.sync_log(events).await;
        self.note_event(&event, seq);
        self.publish_event(events, event).await;
    }

    pub(super) async fn open_question(
        &mut self,
        call_id: &str,
        questions: Vec<Question>,
        reply: oneshot::Sender<AskReply>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let turn = self.running_turn().unwrap_or(self.turns);
        self.ask_logged(turn, call_id, questions.clone(), events)
            .await;
        self.question = Some(OpenQuestion {
            call_id: call_id.to_owned(),
            questions,
            reply,
            asked: self.asked_now(),
        });
    }

    async fn open_posted(
        &mut self,
        call_id: &str,
        questions: Vec<Question>,
        reply: oneshot::Sender<api_questions::Posted>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if self.posted.is_some() {
            let _ = reply.send(api_questions::Posted::Busy);
            return;
        }
        let turn = self.running_turn().unwrap_or(self.turns);
        self.ask_logged(turn, call_id, questions.clone(), events)
            .await;
        self.posted = Some(Posted {
            call_id: call_id.to_owned(),
            questions,
            state: PostedState::Open,
        });
        let _ = reply.send(api_questions::Posted::Open);
    }

    async fn withdraw_posted(
        &mut self,
        reply: oneshot::Sender<Withdrawn>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if !self.posted.as_ref().is_some_and(Posted::is_open) {
            let _ = reply.send(Withdrawn::NothingOpen);
            return;
        }
        self.close_posted(QuestionEnd::Withdrawn, events).await;
        let _ = reply.send(Withdrawn::Done);
    }

    pub(super) async fn answer_command(
        &mut self,
        call_id: String,
        answers: Vec<Answer>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let mut close_bad = false;
        let checked = if let Some(open) = self.question.as_ref().filter(|q| q.call_id == call_id) {
            close_bad = open.questions.iter().any(Question::choice_only);
            check_answers(&open.questions, &answers)
                .map(|()| true)
                .map_err(|why| (RejectKind::BadAnswer, Some(why)))
        } else if let Some(posted) = self
            .posted
            .as_ref()
            .filter(|p| p.is_open() && p.call_id == call_id)
        {
            check_answers(&posted.questions, &answers)
                .map(|()| false)
                .map_err(|why| (RejectKind::BadAnswer, Some(why)))
        } else {
            Err((RejectKind::NoQuestion, None))
        };
        match checked {
            Err((kind, why)) => {
                let event = AgentEvent::Rejected {
                    reason: answer_refusal(&kind, &call_id, why.as_deref()),
                    id: None,
                    kind: Some(kind),
                    request: None,
                };
                self.emit(events, event).await;
                if close_bad {
                    self.close_question(QuestionEnd::Stopped, events).await;
                }
            }
            Ok(true) => {
                self.close_question(QuestionEnd::Answered { answers }, events)
                    .await;
            }
            Ok(false) => {
                self.close_posted(QuestionEnd::Answered { answers }, events)
                    .await;
            }
        }
    }

    pub(super) async fn close_posted(
        &mut self,
        how: QuestionEnd,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        if self.close_posted_unsynced(how, events).await {
            self.sync_log(events).await;
        }
    }

    async fn close_posted_unsynced(
        &mut self,
        how: QuestionEnd,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        let Some(posted) = self.posted.as_ref().filter(|p| p.is_open()).cloned() else {
            return false;
        };
        let turn = self.running_turn().unwrap_or(self.turns);
        let event = AgentEvent::QuestionClosed {
            call_id: posted.call_id.clone(),
            how: how.clone(),
        };
        self.emit_unboxed(events, event, Some(turn)).await;
        let letter = match &how {
            QuestionEnd::Answered { answers } => Some((
                crate::tool::question::answered_text(&posted.questions, answers),
                true,
            )),
            QuestionEnd::Stopped => Some((crate::tool::question::CLOSED_NOTE.to_owned(), false)),
            QuestionEnd::Withdrawn | QuestionEnd::MessageInstead | QuestionEnd::Interrupted => None,
        };
        if let Some((text, wake)) = letter {
            let id = self
                .question_letter(&posted.call_id, text, wake, events)
                .await;
            self.posted = Some(Posted {
                state: PostedState::Ending(Some(id)),
                ..posted
            });
        } else {
            self.posted = None;
        }
        true
    }

    pub(super) async fn close_resumed_box(&mut self, events: &mpsc::Sender<AgentEvent>) {
        if let Some(open) = self.resumed.as_mut().and_then(|r| r.process_box.take()) {
            let text = process_box_interrupted(open.kind, open.process);
            self.question_letter(&open.call_id, text, false, events)
                .await;
        }
    }

    async fn question_letter(
        &mut self,
        call_id: &str,
        text: String,
        wake: bool,
        events: &mpsc::Sender<AgentEvent>,
    ) -> InputId {
        let id = self.next_question_letter();
        let from = MailFrom {
            agent: self.path(),
            kind: MailKind::Question,
            mail: MailId(call_id.to_owned()),
            wake,
            plugin: None,
        };
        self.push_letter(id.clone(), from, text, Vec::new(), events)
            .await;
        id
    }

    pub(super) fn seed_question_letters(&mut self, records: &[LogRecord]) {
        let accepted = records.iter().filter_map(|r| match &r.event {
            LogEvent::InputAccepted { id, .. } => Some(id.as_str()),
            _ => None,
        });
        self.question_letters = self
            .question_letters
            .max(InputId::highest_numbered(QUESTION_LETTER_PREFIX, accepted));
    }

    fn next_question_letter(&mut self) -> InputId {
        self.question_letters += 1;
        InputId(format!("{QUESTION_LETTER_PREFIX}{}", self.question_letters))
    }

    pub(super) async fn stop_posted(&mut self, events: &mpsc::Sender<AgentEvent>) {
        self.close_posted(QuestionEnd::Stopped, events).await;
        self.close_box(SecretRequestEnd::Stopped, None, events)
            .await;
    }

    pub(super) fn posted_committed(&mut self, id: &InputId) {
        if self
            .posted
            .as_ref()
            .is_some_and(|p| matches!(&p.state, PostedState::Ending(Some(letter)) if letter == id))
        {
            self.posted = None;
        }
    }

    pub(super) fn posted_event(&self) -> Option<AgentEvent> {
        let posted = self.posted.as_ref().filter(|p| p.is_open())?;
        Some(AgentEvent::QuestionAsked {
            call_id: posted.call_id.clone(),
            questions: posted.questions.clone(),
        })
    }

    pub(super) async fn announce_posted(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let Some(posted) = self.posted.clone() else {
            return;
        };
        match posted.state {
            PostedState::Open => {
                self.publish_event(
                    events,
                    AgentEvent::QuestionAsked {
                        call_id: posted.call_id,
                        questions: posted.questions,
                    },
                )
                .await;
            }
            PostedState::Ending(None) => {
                let turn = self.turns;
                self.ask_logged(turn, &posted.call_id, posted.questions.clone(), events)
                    .await;
                self.posted = Some(Posted {
                    state: PostedState::Open,
                    ..posted
                });
            }
            PostedState::Ending(Some(_)) => {}
        }
    }

    pub(super) async fn withdraw_dropped_posted(
        &mut self,
        target: Option<&Posted>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let same_open = matches!(
            (&self.posted, target),
            (Some(now), Some(want)) if now.is_open() && now.call_id == want.call_id
        );
        if same_open {
            return;
        }
        if self.posted.as_ref().is_some_and(Posted::is_open) {
            self.close_posted_unsynced(QuestionEnd::Withdrawn, events)
                .await;
        } else {
            self.posted = None;
        }
    }

    pub(super) async fn reopen_posted(
        &mut self,
        target: Option<Posted>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(want) = target else {
            return;
        };
        if self
            .posted
            .as_ref()
            .is_some_and(|now| now.is_open() && now.call_id == want.call_id)
        {
            return;
        }
        let turn = self.turns;
        self.ask_logged(turn, &want.call_id, want.questions.clone(), events)
            .await;
        self.posted = Some(Posted {
            state: PostedState::Open,
            ..want
        });
    }

    pub(super) async fn close_question(
        &mut self,
        how: QuestionEnd,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let reply = match &how {
            QuestionEnd::Answered { answers } => Some(AskReply::Answered {
                answers: answers.clone(),
            }),
            QuestionEnd::MessageInstead => Some(AskReply::MessageInstead),
            QuestionEnd::Stopped | QuestionEnd::Interrupted | QuestionEnd::Withdrawn => None,
        };
        self.end_question(how, reply, events).await;
    }

    async fn end_question(
        &mut self,
        how: QuestionEnd,
        reply: Option<AskReply>,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Some(open) = self.question.take() else {
            return;
        };
        let event = AgentEvent::QuestionClosed {
            call_id: open.call_id,
            how,
        };
        self.emit(events, event).await;
        if let Some(reply) = reply {
            let _ = open.reply.send(reply);
        }
    }
}
