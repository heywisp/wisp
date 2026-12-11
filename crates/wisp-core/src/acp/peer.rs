use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use wisp_protocol::ExitStatus;

use crate::jobs::{GroupKill, ProcessGroup, mark_job, private_command};

use super::link::{self, AskState, Phase, Response};
use super::{AcpError, Event, Launch, env_allow_list, lock};

const EXIT_GRACE: Duration = Duration::from_millis(500);

pub(super) struct Incoming {
    pub(super) id: Option<Value>,
    pub(super) method: String,
    pub(super) params: Value,
    pub(super) replay: bool,
    pub(super) in_prompt: bool,
}

struct Pending {
    method: &'static str,
    applied: Option<(String, String)>,
    tx: oneshot::Sender<Result<Response, AcpError>>,
}

struct ReplyBatch {
    frames: Vec<Value>,
    done: oneshot::Sender<Result<(), AcpError>>,
}

enum ChildState {
    Running(ProcessGroup),
    Reaped(Option<ExitStatus>),
}

struct State {
    next_id: u64,
    pending: BTreeMap<u64, Pending>,
    cause: Option<AcpError>,
    ended: Option<AcpError>,
}

struct PeerInner {
    kill: GroupKill,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<ChildState>,
    state: Mutex<State>,
    events_tx: mpsc::UnboundedSender<Event>,
    asks: Arc<Mutex<AskState>>,
    reply_tx: mpsc::UnboundedSender<ReplyBatch>,
}

#[derive(Clone)]
pub(super) struct Peer {
    inner: Arc<PeerInner>,
}

#[cfg(unix)]
pub fn find_agy() -> Option<PathBuf> {
    let path = super::process_env("PATH");
    let home = super::process_env("HOME");
    find_agy_in(path.as_deref(), home.as_deref().map(Path::new))
}

#[cfg(not(unix))]
pub fn find_agy() -> Option<PathBuf> {
    None
}

#[cfg(unix)]
pub fn find_agy_in(path: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(found) = path.and_then(|p| crate::jobs::exec::find_program_in("agy", p)) {
        return Some(found);
    }
    let candidate = home
        .filter(|h| h.is_absolute())?
        .join(super::AGY_FALLBACK_DIR)
        .join("agy");
    crate::jobs::exec::is_executable(&candidate).then_some(candidate)
}

#[cfg(not(unix))]
pub fn find_agy_in(_path: Option<&OsStr>, _home: Option<&Path>) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn exit_of(status: std::process::ExitStatus) -> Option<ExitStatus> {
    crate::jobs::exec::exit_of(status)
}

#[cfg(not(unix))]
fn exit_of(status: std::process::ExitStatus) -> Option<ExitStatus> {
    status.code().map(|code| ExitStatus::Code { code })
}

pub(super) fn spawn(
    launch: &Launch,
    mut env: impl FnMut(&str) -> Option<OsString>,
    events_tx: mpsc::UnboundedSender<Event>,
    asks: Arc<Mutex<AskState>>,
) -> Result<(Peer, JoinHandle<()>), AcpError> {
    let mut path = None;
    let mut home = None;
    let mut vars = Vec::new();
    for name in env_allow_list() {
        if let Some(value) = env(name) {
            match name {
                "PATH" => path = Some(value.clone()),
                "HOME" => home = Some(PathBuf::from(&value)),
                _ => {}
            }
            vars.push((name, value));
        }
    }
    let program = match &launch.program {
        Some(program) => program.clone(),
        None => find_agy_in(path.as_deref(), home.as_deref()).ok_or(AcpError::NotFound)?,
    };
    let mut command = private_command(&program, ["acp"], Some(&launch.cwd));
    command.env_clear();
    for (name, value) in vars {
        command.env(name, value);
    }
    mark_job(&mut command);
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => AcpError::NotFound,
            _ => AcpError::Spawn,
        })?;
    let mut group = ProcessGroup::new(child);
    let kill = group.killer();
    let (Some(stdin), Some(stdout)) = (group.child.stdin.take(), group.child.stdout.take()) else {
        return Err(AcpError::Spawn);
    };
    let (reply_tx, reply_rx) = mpsc::unbounded_channel();
    let peer = Peer {
        inner: Arc::new(PeerInner {
            kill,
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            child: tokio::sync::Mutex::new(ChildState::Running(group)),
            state: Mutex::new(State {
                next_id: 1,
                pending: BTreeMap::new(),
                cause: None,
                ended: None,
            }),
            events_tx,
            asks,
            reply_tx,
        }),
    };
    tokio::spawn(reply_loop(Arc::downgrade(&peer.inner), reply_rx));
    let reader = tokio::spawn(read_loop(peer.clone(), stdout));
    Ok((peer, reader))
}

async fn reply_loop(weak: Weak<PeerInner>, mut rx: mpsc::UnboundedReceiver<ReplyBatch>) {
    while let Some(batch) = rx.recv().await {
        let Some(inner) = weak.upgrade() else {
            let _ = batch.done.send(Err(AcpError::Stopped(None)));
            break;
        };
        let peer = Peer { inner };
        let mut outcome = peer.ended_error().map_or(Ok(()), Err);
        if outcome.is_ok() {
            for frame in batch.frames {
                if let Err(err) = peer.write_or_end(&frame).await {
                    outcome = Err(err);
                    break;
                }
            }
        }
        let _ = batch.done.send(outcome);
    }
}

async fn read_loop(peer: Peer, stdout: tokio::process::ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let (cause, deadline) = loop {
        if peer.ended_error().is_some() {
            break (None, None);
        }
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(n) if n > 0 => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let ok = match serde_json::from_str::<Value>(trimmed) {
                    Ok(frame) => handle_frame(&peer, frame).await.is_ok(),
                    Err(_) => false,
                };
                if !ok {
                    break (Some(AcpError::MalformedFrame), None);
                }
            }
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                break (Some(AcpError::MalformedFrame), None);
            }
            _ => break (None, Some(Instant::now() + EXIT_GRACE)),
        }
    };
    peer.terminate(cause, deadline).await;
}

async fn handle_frame(peer: &Peer, frame: Value) -> Result<(), ()> {
    let object = frame.as_object().ok_or(())?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(());
    }
    let env_extras = link::extra_fields(
        &frame,
        &json!({
            "jsonrpc": null,
            "id": null,
            "method": null,
            "params": null,
            "result": null,
            "error": null,
        }),
    );
    if let Some(method_value) = object.get("method") {
        let (replay, in_prompt) = {
            let locked = lock(&peer.inner.state);
            let has = |m| locked.pending.values().any(|p| p.method == m);
            (has("session/load"), has("session/prompt"))
        };
        let valid_id = match object.get("id") {
            None | Some(Value::Null) => Ok(None),
            Some(id) if id.is_string() || id.is_number() => Ok(Some(id.clone())),
            Some(_) => Err(()),
        };
        let is_req = valid_id.as_ref().is_ok_and(Option::is_some);
        link::emit_extras(&peer.inner.events_tx, is_req, replay, env_extras);
        let method = method_value.as_str().ok_or(())?;
        let id = valid_id?;
        let item = Incoming {
            id,
            method: method.to_owned(),
            params: object.get("params").cloned().unwrap_or(Value::Null),
            replay,
            in_prompt,
        };
        link::dispatch_incoming(peer, &peer.inner.asks, &peer.inner.events_tx, item).await;
        return Ok(());
    }
    link::emit_extras(&peer.inner.events_tx, false, false, env_extras);
    let id = object
        .get("id")
        .filter(|id| id.is_number() || id.is_string())
        .ok_or(())?;
    let outcome = match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(err)) => {
            let code = err.get("code").and_then(Value::as_i64).ok_or(())?;
            let known = json!({"code": null, "message": null, "data": null});
            let extras = link::extra_fields(err, &known);
            link::emit_extras(&peer.inner.events_tx, false, false, extras);
            Err(if code == -32000 {
                AcpError::AuthRequired
            } else {
                AcpError::Rpc { code }
            })
        }
        _ => return Err(()),
    };
    let found = id.as_u64().and_then(|num| {
        lock(&peer.inner.state)
            .pending
            .get(&num)
            .map(|p| (num, p.method))
    });
    let Some((num, method)) = found else {
        return Err(());
    };
    let result = match outcome {
        Ok(raw) => match link::decode_response(method, raw) {
            Ok((response, extras)) => {
                link::emit_extras(&peer.inner.events_tx, false, false, extras);
                Ok(response)
            }
            Err(AcpError::MalformedFrame) => return Err(()),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };
    if method == "session/prompt"
        && let Err(err) = link::end_prompt(peer, &peer.inner.asks).await
    {
        let entry = lock(&peer.inner.state).pending.remove(&num);
        if let Some(entry) = entry {
            let _ = entry.tx.send(Err(err));
        }
        return Ok(());
    }
    let Some(entry) = lock(&peer.inner.state).pending.remove(&num) else {
        return Ok(());
    };
    let config = match &result {
        Ok(Response::Session(r)) => r.config_options.clone().map(|o| (o, None)),
        Ok(Response::SetOption(r)) => Some((r.config_options.clone(), entry.applied)),
        _ => None,
    };
    if let Some((options, applied)) = config {
        let event = Event::ConfigOptions { options, applied };
        let _ = peer.inner.events_tx.send(event);
    }
    let _ = entry.tx.send(result);
    Ok(())
}

async fn reap_child(inner: &PeerInner) -> Option<ExitStatus> {
    let mut slot = inner.child.lock().await;
    match &mut *slot {
        ChildState::Reaped(detail) => *detail,
        ChildState::Running(group) => {
            let detail = group.child.wait().await.ok().and_then(exit_of);
            *slot = ChildState::Reaped(detail);
            detail
        }
    }
}

async fn end_process(inner: &PeerInner, deadline: Option<Instant>) -> Option<ExitStatus> {
    if let Some(deadline) = deadline
        && let Ok(detail) = tokio::time::timeout_at(deadline, async {
            inner.stdin.lock().await.take();
            reap_child(inner).await
        })
        .await
    {
        return detail;
    }
    inner.kill.kill();
    reap_child(inner).await
}

impl Peer {
    pub(super) async fn request(
        &self,
        method: &'static str,
        params: impl Serialize,
        applied: Option<(String, String)>,
    ) -> Result<Response, AcpError> {
        let params = serde_json::to_value(params).map_err(|_| AcpError::MalformedFrame)?;
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut locked = lock(&self.inner.state);
            if let Some(error) = &locked.ended {
                return Err(error.clone());
            }
            if method == "session/prompt" && !lock(&self.inner.asks).begin_prompt() {
                return Err(AcpError::Stopped(None));
            }
            let id = locked.next_id;
            locked.next_id += 1;
            locked.pending.insert(
                id,
                Pending {
                    method,
                    applied,
                    tx,
                },
            );
            id
        };
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write_or_end(&frame).await?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(self.ended_error().unwrap_or(AcpError::Stopped(None))),
        }
    }

    pub(super) async fn notify(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<(), AcpError> {
        let params = serde_json::to_value(params).map_err(|_| AcpError::MalformedFrame)?;
        self.write_or_end(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    fn ended_error(&self) -> Option<AcpError> {
        lock(&self.inner.state).ended.clone()
    }

    pub(super) fn enqueue_replies(
        &self,
        replies: Vec<(Value, impl Serialize)>,
    ) -> Result<oneshot::Receiver<Result<(), AcpError>>, AcpError> {
        let mut frames = Vec::with_capacity(replies.len());
        for (id, result) in replies {
            let result = serde_json::to_value(result).map_err(|_| AcpError::MalformedFrame)?;
            frames.push(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
        let (done, rx) = oneshot::channel();
        let _ = self.inner.reply_tx.send(ReplyBatch { frames, done });
        Ok(rx)
    }

    pub(super) async fn wait_replies(
        &self,
        rx: oneshot::Receiver<Result<(), AcpError>>,
    ) -> Result<(), AcpError> {
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(self.ended_error().unwrap_or(AcpError::Stopped(None))),
        }
    }

    pub(super) async fn respond_error(&self, id: &Value, code: i64, message: &str) {
        let frame =
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        let _ = self.write_or_end(&frame).await;
    }

    async fn write_or_end(&self, frame: &Value) -> Result<(), AcpError> {
        if self.write_frame(frame).await.is_ok() {
            return Ok(());
        }
        Err(self
            .terminate(None, Some(Instant::now() + EXIT_GRACE))
            .await)
    }

    async fn write_frame(&self, frame: &Value) -> Result<(), ()> {
        let mut line = serde_json::to_string(frame).map_err(|_| ())?;
        line.push('\n');
        let mut stdin = self.inner.stdin.lock().await;
        let Some(writer) = stdin.as_mut() else {
            return Err(());
        };
        if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
            stdin.take();
            return Err(());
        }
        Ok(())
    }

    fn is_reaped(&self) -> bool {
        self.inner
            .child
            .try_lock()
            .is_ok_and(|slot| matches!(*slot, ChildState::Reaped(_)))
    }

    pub(super) fn abort_on_drop(&self, reader: Option<&JoinHandle<()>>) {
        self.inner.kill.kill();
        if let Some(handle) = reader {
            handle.abort();
        }
        lock(&self.inner.asks).transition(Phase::Stopped);
        if !self.is_reaped()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let peer = self.clone();
            rt.spawn(async move {
                peer.shutdown(None).await;
            });
        }
    }

    pub(super) async fn shutdown(&self, deadline: Option<Instant>) {
        self.terminate(None, deadline).await;
    }

    async fn terminate(&self, cause: Option<AcpError>, deadline: Option<Instant>) -> AcpError {
        if let Some(cause) = cause {
            lock(&self.inner.state).cause.get_or_insert(cause);
        }
        let detail = end_process(&self.inner, deadline).await;
        let (error, pending) = {
            let mut locked = lock(&self.inner.state);
            if let Some(ended) = &locked.ended {
                (ended.clone(), BTreeMap::new())
            } else {
                let error = locked.cause.clone().unwrap_or(AcpError::Stopped(detail));
                locked.ended = Some(error.clone());
                lock(&self.inner.asks).transition(Phase::Stopped);
                let _ = self.inner.events_tx.send(Event::Ended(error.clone()));
                (error, std::mem::take(&mut locked.pending))
            }
        };
        for entry in pending.into_values() {
            let _ = entry.tx.send(Err(error.clone()));
        }
        error
    }
}
