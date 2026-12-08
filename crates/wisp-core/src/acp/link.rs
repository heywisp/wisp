use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wisp_protocol::ExitStatus;

use super::peer::{self, Incoming, Peer};
use super::wire;
use super::{
    AGY_NOT_FOUND, AUTH_REQUIRED, Event, Launch, REFUSED_METHODS, SLOW_START, UnknownKind, lock,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    NotFound,
    AuthRequired,
    UnsupportedVersion(u16),
    SlowStart,
    Stopped(Option<ExitStatus>),
    MalformedFrame,
    Rpc { code: i64 },
    ModelRefused { code: i64 },
    Spawn,
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str(AGY_NOT_FOUND),
            Self::AuthRequired => f.write_str(AUTH_REQUIRED),
            Self::UnsupportedVersion(version) => write!(
                f,
                "This Antigravity speaks ACP version {version}; Wisp speaks version 1."
            ),
            Self::SlowStart => f.write_str(SLOW_START),
            Self::Stopped(Some(ExitStatus::Code { code })) => write!(
                f,
                "Antigravity stopped (exit code {code}). Your next message starts it again."
            ),
            Self::Stopped(Some(ExitStatus::Signal { signal })) => write!(
                f,
                "Antigravity stopped (signal {signal}). Your next message starts it again."
            ),
            Self::Stopped(None) => {
                f.write_str("Antigravity stopped. Your next message starts it again.")
            }
            Self::MalformedFrame => f.write_str("Antigravity sent a reply Wisp couldn't read."),
            Self::Rpc { code } => write!(f, "Antigravity reported an error (code {code})."),
            Self::ModelRefused { code } => {
                write!(f, "Antigravity refused that model (code {code}).")
            }
            Self::Spawn => f.write_str("Antigravity couldn't be started."),
        }
    }
}

impl std::error::Error for AcpError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenSource {
    New,
    Resumed,
    Loaded,
    FreshAfterReopenFailed,
}

#[derive(Debug, Clone)]
pub struct OpenResult {
    pub session_id: String,
    pub source: OpenSource,
    pub config_options: Option<Vec<wire::ConfigOption>>,
}

pub(super) enum Response {
    Initialize(wire::InitializeResponse),
    Session(wire::SessionResponse),
    Prompt(wire::PromptResponse),
    SetOption(wire::SetConfigOptionResponse),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Idle,
    Active,
    Cancelling,
    Closing,
    Stopped,
}

enum Ask {
    Open(Vec<String>),
    Settled,
}

enum AskAction {
    Live,
    Cancel,
    Ignore,
}

#[derive(Default)]
pub(super) struct AskState {
    phase: Phase,
    asks: Vec<(Value, Ask)>,
    prompt: CancellationToken,
}

impl AskState {
    pub(super) fn begin_prompt(&mut self) -> bool {
        if self.phase != Phase::Idle {
            return false;
        }
        self.phase = Phase::Active;
        self.prompt = CancellationToken::new();
        true
    }

    fn accept(&mut self, id: &Value, allowed: Vec<String>, replay: bool) -> AskAction {
        if self.phase == Phase::Stopped {
            return AskAction::Ignore;
        }
        if let Some((_, state)) = self.asks.iter_mut().find(|(seen, _)| seen == id) {
            return match std::mem::replace(state, Ask::Settled) {
                Ask::Open(_) => AskAction::Cancel,
                Ask::Settled => AskAction::Ignore,
            };
        }
        if !replay && self.phase == Phase::Active {
            self.asks.push((id.clone(), Ask::Open(allowed)));
            AskAction::Live
        } else {
            self.asks.push((id.clone(), Ask::Settled));
            AskAction::Cancel
        }
    }

    fn take_open(&mut self, id: &Value) -> Option<Vec<String>> {
        let (_, state) = self.asks.iter_mut().find(|(seen, _)| seen == id)?;
        match std::mem::replace(state, Ask::Settled) {
            Ask::Open(allowed) => Some(allowed),
            Ask::Settled => None,
        }
    }

    pub(super) fn transition(&mut self, next: Phase) -> Vec<Value> {
        if self.phase == Phase::Stopped
            || (self.phase == Phase::Closing && next != Phase::Stopped)
            || (self.phase == Phase::Idle && next == Phase::Cancelling)
        {
            return Vec::new();
        }
        self.phase = next;
        self.prompt.cancel();
        let mut out = Vec::new();
        for (id, state) in &mut self.asks {
            if matches!(std::mem::replace(state, Ask::Settled), Ask::Open(_))
                && next != Phase::Stopped
            {
                out.push(id.clone());
            }
        }
        out
    }
}

struct PromptGuard<'a> {
    peer: &'a Peer,
    armed: bool,
}

impl Drop for PromptGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.peer.abort_on_drop(None);
        }
    }
}

#[derive(Clone)]
pub struct Control {
    peer: Peer,
    session_id: Arc<Mutex<Option<String>>>,
    asks: Arc<Mutex<AskState>>,
    close_limit: Duration,
}

impl Control {
    pub async fn cancel(&self) -> Result<(), AcpError> {
        let rx = {
            let mut locked = lock(&self.asks);
            let to_cancel = locked.transition(Phase::Cancelling);
            enqueue_cancels(&self.peer, to_cancel)?
        };
        self.peer.wait_replies(rx).await?;
        let session_id = lock(&self.session_id).clone();
        if let Some(session_id) = session_id {
            self.peer
                .notify("session/cancel", wire::CancelNotification { session_id })
                .await?;
        }
        Ok(())
    }

    pub(crate) fn prompt_stop(&self) -> CancellationToken {
        lock(&self.asks).prompt.clone()
    }

    pub fn queue_permission(&self, id: &Value, option_id: Option<&str>) -> Result<bool, AcpError> {
        self.enqueue_permission(id, option_id)
            .map(|rx| rx.is_some())
    }

    fn enqueue_permission(
        &self,
        id: &Value,
        option_id: Option<&str>,
    ) -> Result<Option<oneshot::Receiver<Result<(), AcpError>>>, AcpError> {
        let mut locked = lock(&self.asks);
        let Some(allowed) = locked.take_open(id) else {
            return Ok(None);
        };
        self.peer
            .enqueue_replies(vec![(id.clone(), permission_reply(option_id, &allowed))])
            .map(Some)
    }

    pub async fn answer_permission(
        &self,
        id: &Value,
        option_id: Option<&str>,
    ) -> Result<(), AcpError> {
        match self.enqueue_permission(id, option_id)? {
            Some(rx) => self.peer.wait_replies(rx).await,
            None => Ok(()),
        }
    }

    pub async fn close(&self) {
        self.shutdown(self.close_limit).await;
    }

    pub async fn stop(&self) {
        self.shutdown(Duration::ZERO).await;
    }

    async fn shutdown(&self, grace: Duration) {
        let deadline = (!grace.is_zero()).then(|| Instant::now() + grace);
        let rx = {
            let mut locked = lock(&self.asks);
            if deadline.is_some() {
                let to_cancel = locked.transition(Phase::Closing);
                enqueue_cancels(&self.peer, to_cancel).ok()
            } else {
                locked.transition(Phase::Stopped);
                None
            }
        };
        if let Some(deadline) = deadline
            && let Some(rx) = rx
        {
            let _ = tokio::time::timeout_at(deadline, self.peer.wait_replies(rx)).await;
        }
        self.peer.shutdown(deadline).await;
    }
}

pub struct Link {
    control: Control,
    reader: JoinHandle<()>,
    cwd: PathBuf,
    mcp_servers: Vec<Value>,
    start_deadline: Instant,
    capabilities: wire::AgentCapabilities,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.control.peer.abort_on_drop(Some(&self.reader));
    }
}

fn project_known<T: DeserializeOwned + Serialize>(raw: Value) -> Result<(T, Value), AcpError> {
    let typed: T = serde_json::from_value(raw).map_err(|_| AcpError::MalformedFrame)?;
    let encoded = serde_json::to_value(&typed).map_err(|_| AcpError::MalformedFrame)?;
    Ok((typed, encoded))
}

fn decode_known<T: DeserializeOwned + Serialize>(raw: Value) -> Result<(T, Vec<Value>), AcpError> {
    let (typed, encoded) = project_known(raw.clone())?;
    Ok((typed, extra_fields(&raw, &encoded)))
}

pub(super) fn decode_response(
    method: &str,
    raw: Value,
) -> Result<(Response, Vec<Value>), AcpError> {
    match method {
        "initialize" => {
            if let Some(version) = raw
                .get("protocolVersion")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                && version != 1
            {
                return Err(AcpError::UnsupportedVersion(version));
            }
            decode_known(raw).map(|(r, e)| (Response::Initialize(r), e))
        }
        "session/new" | "session/load" | "session/resume" => {
            let (resp, extras) = decode_known::<wire::SessionResponse>(raw)?;
            if method == "session/new" && resp.session_id.is_none() {
                return Err(AcpError::MalformedFrame);
            }
            Ok((Response::Session(resp), extras))
        }
        "session/prompt" => decode_known(raw).map(|(r, e)| (Response::Prompt(r), e)),
        "session/set_config_option" => decode_known(raw).map(|(r, e)| (Response::SetOption(r), e)),
        _ => Err(AcpError::MalformedFrame),
    }
}

fn permission_reply(choice: Option<&str>, allowed: &[String]) -> wire::PermissionResponse {
    let outcome = match choice {
        Some(id) if allowed.iter().any(|candidate| candidate == id) => {
            wire::PermissionOutcome::Selected {
                option_id: id.to_owned(),
            }
        }
        _ => wire::PermissionOutcome::Cancelled,
    };
    wire::PermissionResponse { outcome }
}

fn enqueue_cancels(
    peer: &Peer,
    ids: Vec<Value>,
) -> Result<oneshot::Receiver<Result<(), AcpError>>, AcpError> {
    let replies = ids
        .into_iter()
        .map(|id| (id, permission_reply(None, &[])))
        .collect();
    peer.enqueue_replies(replies)
}

fn unknown_field(request: bool, replay: bool, extras: Vec<Value>) -> Option<Event> {
    (!extras.is_empty()).then_some(Event::Unknown {
        kind: UnknownKind::UnknownField,
        request,
        replay,
        known_method: None,
        raw: Value::Array(extras),
    })
}

pub(super) fn emit_extras(
    events_tx: &mpsc::UnboundedSender<Event>,
    request: bool,
    replay: bool,
    extras: Vec<Value>,
) {
    if let Some(event) = unknown_field(request, replay, extras) {
        let _ = events_tx.send(event);
    }
}

impl Link {
    pub async fn start(
        launch: Launch,
        env: impl FnMut(&str) -> Option<OsString>,
        events_tx: mpsc::UnboundedSender<Event>,
    ) -> Result<Self, AcpError> {
        let asks = Arc::new(Mutex::new(AskState::default()));
        let start_deadline = Instant::now() + launch.start_limit;
        let (peer, reader) = peer::spawn(&launch, env, events_tx, Arc::clone(&asks))?;
        let mut link = Self {
            control: Control {
                peer,
                session_id: Arc::new(Mutex::new(None)),
                asks,
                close_limit: launch.close_limit,
            },
            reader,
            cwd: launch.cwd,
            mcp_servers: launch.mcp_servers,
            start_deadline,
            capabilities: wire::AgentCapabilities::default(),
        };
        let init_req = wire::InitializeRequest {
            protocol_version: 1,
            client_capabilities: wire::ClientCapabilities {},
            client_info: wire::ClientInfo {
                name: "wisp".into(),
                version: crate::version::wisp_version(),
            },
        };
        let init = tokio::time::timeout_at(
            start_deadline,
            link.control.peer.request("initialize", init_req, None),
        )
        .await
        .unwrap_or(Err(AcpError::SlowStart))
        .and_then(|resp| match resp {
            Response::Initialize(init) => Ok(init),
            _ => Err(AcpError::MalformedFrame),
        });
        match init {
            Ok(response) => {
                link.capabilities = response.agent_capabilities;
                Ok(link)
            }
            Err(error) => {
                link.stop().await;
                Err(error)
            }
        }
    }

    #[must_use]
    pub fn control(&self) -> Control {
        self.control.clone()
    }

    #[must_use]
    pub fn supports_images(&self) -> bool {
        self.capabilities.prompt_capabilities.image
    }

    pub async fn open(&self, logged_id: Option<&str>) -> Result<OpenResult, AcpError> {
        match tokio::time::timeout_at(self.start_deadline, self.open_inner(logged_id)).await {
            Ok(result) => result,
            Err(_) => {
                self.stop().await;
                Err(AcpError::SlowStart)
            }
        }
    }

    async fn open_request(
        &self,
        method: &'static str,
        session_id: Option<String>,
        source: OpenSource,
    ) -> Result<OpenResult, AcpError> {
        let req = wire::SessionOpenRequest {
            session_id: session_id.clone(),
            cwd: self.cwd.clone(),
            mcp_servers: self.mcp_servers.clone(),
        };
        let Response::Session(response) = self.control.peer.request(method, req, None).await?
        else {
            return Err(AcpError::MalformedFrame);
        };
        let final_id = session_id
            .or(response.session_id)
            .ok_or(AcpError::MalformedFrame)?;
        *lock(&self.control.session_id) = Some(final_id.clone());
        Ok(OpenResult {
            session_id: final_id,
            source,
            config_options: response.config_options,
        })
    }

    async fn open_inner(&self, logged_id: Option<&str>) -> Result<OpenResult, AcpError> {
        let Some(id) = logged_id else {
            return self
                .open_request("session/new", None, OpenSource::New)
                .await;
        };
        let reopen = if self.capabilities.session_capabilities.resume.is_some() {
            Some(("session/resume", OpenSource::Resumed))
        } else if self.capabilities.load_session {
            Some(("session/load", OpenSource::Loaded))
        } else {
            None
        };
        if let Some((method, source)) = reopen {
            match self.open_request(method, Some(id.to_owned()), source).await {
                Err(AcpError::Rpc { code: -32002 }) => {}
                other => return other,
            }
        }
        self.open_request("session/new", None, OpenSource::FreshAfterReopenFailed)
            .await
    }

    pub async fn prompt(
        &mut self,
        prompt: Vec<wire::PromptBlock>,
    ) -> Result<wire::PromptResponse, AcpError> {
        let req = wire::PromptRequest {
            session_id: self.require_session()?,
            prompt,
        };
        let mut guard = PromptGuard {
            peer: &self.control.peer,
            armed: true,
        };
        let result = self.control.peer.request("session/prompt", req, None).await;
        guard.armed = false;
        match result? {
            Response::Prompt(response) => Ok(response),
            _ => Err(AcpError::MalformedFrame),
        }
    }

    pub async fn set_option(
        &self,
        config_id: &str,
        value: &str,
    ) -> Result<wire::SetConfigOptionResponse, AcpError> {
        let req = wire::SetConfigOptionRequest {
            session_id: self.require_session()?,
            config_id: config_id.to_owned(),
            value: value.to_owned(),
        };
        let applied = Some((config_id.to_owned(), value.to_owned()));
        match self
            .control
            .peer
            .request("session/set_config_option", req, applied)
            .await?
        {
            Response::SetOption(response) => Ok(response),
            _ => Err(AcpError::MalformedFrame),
        }
    }

    pub async fn close(&self) {
        self.control.close().await;
        self.reader.abort();
    }

    pub async fn stop(&self) {
        self.control.stop().await;
        self.reader.abort();
    }

    fn require_session(&self) -> Result<String, AcpError> {
        lock(&self.control.session_id)
            .clone()
            .ok_or(AcpError::Stopped(None))
    }
}

pub(super) async fn end_prompt(peer: &Peer, asks: &Mutex<AskState>) -> Result<(), AcpError> {
    let rx = {
        let mut locked = lock(asks);
        let to_cancel = locked.transition(Phase::Idle);
        enqueue_cancels(peer, to_cancel)?
    };
    peer.wait_replies(rx).await
}

pub(super) async fn dispatch_incoming(
    peer: &Peer,
    asks: &Mutex<AskState>,
    events_tx: &mpsc::UnboundedSender<Event>,
    item: Incoming,
) {
    let (request, known_method) = match (item.method.as_str(), item.id) {
        ("session/update", None) => {
            for event in update_events(&item.params, item.replay, item.in_prompt) {
                let _ = events_tx.send(event);
            }
            return;
        }
        ("session/request_permission", Some(id)) => {
            let decoded = decode_known::<wire::PermissionRequest>(item.params.clone());
            if let Ok((perm, extras)) = decoded {
                emit_extras(events_tx, true, item.replay, extras);
                let allowed = perm.options.iter().map(|o| o.option_id.clone()).collect();
                let (action, rx) = {
                    let mut locked = lock(asks);
                    let action = locked.accept(&id, allowed, item.replay);
                    let rx = match action {
                        AskAction::Cancel => enqueue_cancels(peer, vec![id.clone()]).ok(),
                        AskAction::Live | AskAction::Ignore => None,
                    };
                    (action, rx)
                };
                let rx = match action {
                    AskAction::Ignore => return,
                    AskAction::Cancel => rx,
                    AskAction::Live => {
                        if events_tx
                            .send(Event::Permission {
                                id: id.clone(),
                                request: Box::new(perm),
                            })
                            .is_err()
                        {
                            let mut locked = lock(asks);
                            if locked.take_open(&id).is_some() {
                                enqueue_cancels(peer, vec![id]).ok()
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(rx) = rx {
                    let _ = peer.wait_replies(rx).await;
                }
                return;
            }
            peer.respond_error(&id, -32602, "invalid params").await;
            (true, None)
        }
        (method, Some(id)) => {
            peer.respond_error(&id, -32601, "method not found").await;
            (
                true,
                REFUSED_METHODS
                    .iter()
                    .copied()
                    .find(|&known| known == method),
            )
        }
        (_, None) => (false, None),
    };
    let _ = events_tx.send(Event::Unknown {
        kind: UnknownKind::UnknownMethod,
        request,
        replay: item.replay,
        known_method,
        raw: item.params,
    });
}

#[must_use]
pub fn update_of(params: &Value, replay: bool) -> Vec<Event> {
    update_events(params, replay, false)
}

fn update_events(params: &Value, replay: bool, in_prompt: bool) -> Vec<Event> {
    let Ok((notification, mut typed)) = project_known::<wire::SessionNotification>(params.clone())
    else {
        let raw = params
            .get("update")
            .cloned()
            .unwrap_or_else(|| params.clone());
        let mut events = vec![Event::Unknown {
            kind: UnknownKind::UnknownUpdate,
            request: false,
            replay,
            known_method: None,
            raw,
        }];
        if params.get("update").is_some() {
            let known = json!({"sessionId": null, "update": null});
            events.extend(unknown_field(false, replay, extra_fields(params, &known)));
        }
        return events;
    };
    let event = match notification.update {
        wire::SessionUpdate::AgentMessageChunk {
            content: wire::ChunkContent::Other(raw),
        }
        | wire::SessionUpdate::AgentThoughtChunk {
            content: wire::ChunkContent::Other(raw),
        }
        | wire::SessionUpdate::UserMessageChunk {
            content: wire::ChunkContent::Other(raw),
        } => {
            if let Some(update) = typed.get_mut("update").and_then(Value::as_object_mut) {
                update.insert("content".into(), Value::Null);
            }
            Event::Unknown {
                kind: UnknownKind::UnknownContent,
                request: false,
                replay,
                known_method: None,
                raw,
            }
        }
        update => Event::Update {
            update,
            replay,
            in_prompt,
        },
    };
    let mut events = vec![event];
    events.extend(unknown_field(false, replay, extra_fields(params, &typed)));
    events
}

#[must_use]
pub fn extra_fields(raw: &Value, typed: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    collect_extras(raw, typed, &mut out);
    out
}

fn collect_extras(raw: &Value, typed: &Value, out: &mut Vec<Value>) {
    match (raw, typed) {
        (Value::Object(raw_map), Value::Object(typed_map)) => {
            for (key, value) in raw_map {
                if key == "_meta" {
                    match value {
                        Value::Object(meta) => out.extend(meta.values().cloned()),
                        other => out.push(other.clone()),
                    }
                } else if let Some(typed_value) = typed_map.get(key) {
                    collect_extras(value, typed_value, out);
                } else {
                    out.push(value.clone());
                }
            }
        }
        (Value::Array(raw_items), Value::Array(typed_items)) => {
            for (raw_item, typed_item) in raw_items.iter().zip(typed_items) {
                collect_extras(raw_item, typed_item, out);
            }
            out.extend(raw_items.iter().skip(typed_items.len()).cloned());
        }
        _ => {}
    }
}
