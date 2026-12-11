use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock as McpContentBlock,
    Implementation, ListToolsResult, PaginatedRequestParams, RequestId, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt};
use rustix::io::Errno;
use rustix::process::{Pid, geteuid, test_kill_process};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use wisp_protocol::{ContentBlock, link};
use wisp_tool_text::question::SECRET_CAPABILITY;

use crate::jobs::exec::pty::TOOLS_ARG;
use crate::plugin::Registry;
use crate::tool::{ToolEntry, ToolSpec, Toolbox};

pub(crate) const NOT_TEXT: &str = "Wisp left out a part of this result that isn't text.";
pub(crate) const PROMPT_ENDED: &str = "The turn ended before Wisp ran this call.";
pub(crate) const NOT_LISTED: &str = "isn't one of the Wisp tools this chat offers.";

const PREFIX: &str = "wisp-tools-";
const SOCKET: &str = "s";
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

pub(crate) fn barred(toolbox: &Toolbox, registry: Option<&Registry>) -> impl Fn(&str) -> bool {
    move |name| {
        name == crate::search::WEB_SEARCH
            || toolbox
                .get(name)
                .or_else(|| toolbox.held_tool(name))
                .zip(registry)
                .is_some_and(|(found, plugins)| {
                    plugins.plugin_provides(found.tool().id(), SECRET_CAPABILITY)
                })
    }
}

pub(crate) fn listed(
    toolbox: &Toolbox,
    sent: &[ToolSpec],
    registry: Option<&Registry>,
    hidden: impl Fn(&str) -> bool,
) -> Vec<ToolEntry> {
    let barred = barred(toolbox, registry);
    let mut entries: Vec<ToolEntry> = sent
        .iter()
        .filter(|spec| !barred(&spec.name))
        .filter(|spec| !hidden(&spec.name))
        .filter(|spec| toolbox.is_enabled(&spec.name))
        .filter_map(|spec| toolbox.get(&spec.name))
        .cloned()
        .collect();
    entries.sort_by(|a, b| a.spec().name.cmp(&b.spec().name));
    entries.dedup_by(|a, b| a.spec().name == b.spec().name);
    entries
}

pub(crate) struct BridgeCall {
    pub(crate) connection: u64,
    pub(crate) request_id: RequestId,
    pub(crate) cancel: CancellationToken,
    pub(crate) name: String,
    pub(crate) arguments: Map<String, Value>,
    pub(crate) tool: ToolEntry,
    answer: oneshot::Sender<CallToolResult>,
}

impl BridgeCall {
    pub(crate) fn answer(self, content: &[ContentBlock], is_error: bool) {
        let held = crate::session::held();
        let blocks: Vec<McpContentBlock> = content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => McpContentBlock::text(held.mask(text)),
                _ => McpContentBlock::text(NOT_TEXT),
            })
            .collect();
        let result = if is_error {
            CallToolResult::error(blocks)
        } else {
            CallToolResult::success(blocks)
        };
        let _ = self.answer.send(result);
    }
}

pub(crate) struct Bridge {
    dir: TempDir,
    reached: watch::Receiver<bool>,
    cancel: CancellationToken,
    calls: mpsc::UnboundedReceiver<BridgeCall>,
    seen: Vec<(u64, RequestId)>,
    task: Option<JoinHandle<()>>,
}

impl Bridge {
    pub(crate) async fn start(listed: Vec<ToolEntry>, run: Option<&Path>) -> io::Result<Self> {
        let (dir, listener) = bind(run)?;

        let cancel = CancellationToken::new();
        let (calls_tx, calls_rx) = mpsc::unbounded_channel();
        let (reached_tx, reached_rx) = watch::channel(false);
        let tools = Arc::new(listed.into_iter().map(pin_tool).collect());
        let handler = BridgeHandler {
            tools,
            calls: calls_tx,
            reached: reached_tx,
            connection: 0,
        };
        let task = tokio::spawn(serve(listener, handler, cancel.clone()));

        Ok(Self {
            dir,
            reached: reached_rx,
            cancel,
            calls: calls_rx,
            seen: Vec::new(),
            task: Some(task),
        })
    }

    pub(crate) fn folder(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn entry(&self, program: &Path) -> Option<Value> {
        let path = self.dir.path().join(SOCKET);
        let (command, socket) = (program.to_str()?, path.to_str()?);
        Some(json!({
            "name": "wisp",
            "command": command,
            "args": [TOOLS_ARG, socket],
            "env": [],
        }))
    }

    pub(crate) fn reached(&self, limit: Duration) -> impl Future<Output = bool> + use<> {
        let mut reached = self.reached.clone();
        async move {
            if limit.is_zero() {
                return *reached.borrow();
            }
            let listing = reached.wait_for(|&listed| listed);
            let waited = tokio::time::timeout(limit, listing).await;
            matches!(waited, Ok(Ok(_)))
        }
    }

    pub(crate) async fn next_call(&mut self) -> Option<BridgeCall> {
        while let Some(call) = self.calls.recv().await {
            let key = (call.connection, call.request_id.clone());
            if !call.cancel.is_cancelled() && !self.seen.contains(&key) {
                self.seen.push(key);
                return Some(call);
            }
        }
        None
    }

    pub(crate) fn end_prompt(&mut self) {
        while let Ok(call) = self.calls.try_recv() {
            if !call.cancel.is_cancelled() {
                let result = CallToolResult::error(vec![McpContentBlock::text(PROMPT_ENDED)]);
                let _ = call.answer.send(result);
            }
        }
    }

    pub(crate) async fn close(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(crate) fn is_tools_folder(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.starts_with(PREFIX))
}

fn bind(run: Option<&Path>) -> io::Result<(TempDir, UnixListener)> {
    if let Some(run) = run
        && let Ok(bound) = link::private_dir(run).and_then(|()| bind_in(run))
    {
        return Ok(bound);
    }
    bind_in(&std::env::temp_dir())
}

fn bind_in(base: &Path) -> io::Result<(TempDir, UnixListener)> {
    sweep(base);
    let prefix = format!("{PREFIX}{}-", std::process::id());
    let dir = tempfile::Builder::new()
        .prefix(&prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(base)?;
    let listener = UnixListener::bind(dir.path().join(SOCKET))?;
    Ok((dir, listener))
}

fn sweep(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if gone(&path) {
            let socket = path.join(SOCKET);
            if fs::symlink_metadata(&socket).is_ok_and(|meta| meta.file_type().is_socket()) {
                let _ = fs::remove_file(socket);
            }
            let _ = fs::remove_dir(path);
        }
    }
}

fn gone(path: &Path) -> bool {
    let pid = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(PREFIX))
        .and_then(|rest| rest.split('-').next())
        .and_then(|pid| pid.parse::<i32>().ok())
        .filter(|&pid| pid > 0)
        .and_then(Pid::from_raw);
    let (Some(pid), Ok(meta)) = (pid, fs::symlink_metadata(path)) else {
        return false;
    };
    let ours = meta.is_dir() && meta.uid() == geteuid().as_raw();
    ours && test_kill_process(pid) == Err(Errno::SRCH)
}

#[derive(Clone)]
struct BridgeHandler {
    tools: Arc<Vec<(ToolEntry, Tool)>>,
    calls: mpsc::UnboundedSender<BridgeCall>,
    reached: watch::Sender<bool>,
    connection: u64,
}

impl BridgeHandler {
    fn visible(&self) -> impl Iterator<Item = &(ToolEntry, Tool)> {
        self.tools.iter().filter(|(entry, _)| {
            let mcp = entry.tool().host().mcp();
            !mcp.entry_name_hidden(&entry.spec().name)
        })
    }
}

impl ServerHandler for BridgeHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("wisp", env!("CARGO_PKG_VERSION")))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.visible()
            .find(|(_, tool)| tool.name.as_ref() == name)
            .map(|(_, tool)| tool.clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.reached.send_replace(true);
        let tools = self.visible().map(|(_, tool)| tool.clone()).collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        let Some((entry, _)) = self.visible().find(|(t, _)| t.spec().name == name) else {
            let result = CallToolResult::error(vec![McpContentBlock::text(not_listed(&name))]);
            return Ok(CallToolResponse::Complete(result));
        };
        let cancel = context.ct.child_token();
        if cancel.is_cancelled() {
            return Err(ErrorData::internal_error("", None));
        }
        let (answer_tx, answer_rx) = oneshot::channel();
        let call = BridgeCall {
            connection: self.connection,
            request_id: context.id,
            cancel: cancel.clone(),
            name,
            arguments: request.arguments.unwrap_or_default(),
            tool: entry.clone(),
            answer: answer_tx,
        };
        if self.calls.send(call).is_err() {
            cancel.cancel();
            return Err(ErrorData::internal_error("", None));
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ErrorData::internal_error("", None)),
            answer = answer_rx => match answer {
                Ok(result) => Ok(CallToolResponse::Complete(result)),
                Err(_) => Err(ErrorData::internal_error("", None)),
            },
        }
    }
}

fn pin_tool(entry: ToolEntry) -> (ToolEntry, Tool) {
    let tool = mcp_tool(&entry);
    (entry, tool)
}

fn mcp_tool(entry: &ToolEntry) -> Tool {
    let spec = entry.spec();
    let schema = match &spec.input_schema {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let schema = Arc::new(schema);
    Tool::new(spec.name.clone(), spec.description.clone(), schema)
}

pub(crate) fn not_listed(name: &str) -> String {
    let name = crate::session::without_registered_secrets(name);
    format!("{name} {NOT_LISTED}")
}

async fn serve(listener: UnixListener, handler: BridgeHandler, cancel: CancellationToken) {
    let mut connections = JoinSet::new();
    let mut next = 0;
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    next += 1;
                    let handler = BridgeHandler {
                        connection: next,
                        ..handler.clone()
                    };
                    let conn_cancel = cancel.child_token();
                    connections.spawn(serve_connection(stream, handler, conn_cancel));
                }
                Err(_) if cancel.is_cancelled() => break,
                Err(_) => tokio::time::sleep(ACCEPT_PAUSE).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn serve_connection(stream: UnixStream, handler: BridgeHandler, cancel: CancellationToken) {
    let (read, write) = stream.into_split();
    let read = CancelAtEof {
        read,
        cancel: cancel.clone(),
    };
    if let Ok(running) = handler.serve_with_ct((read, write), cancel.clone()).await {
        let _ = cancel.run_until_cancelled(running.waiting()).await;
    }
}

struct CancelAtEof {
    read: OwnedReadHalf,
    cancel: CancellationToken,
}

impl AsyncRead for CancelAtEof {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let room = buf.remaining() > 0;
        let polled = Pin::new(&mut self.read).poll_read(cx, buf);
        let eof = matches!(polled, Poll::Ready(Ok(()))) && room && buf.filled().len() == before;
        if eof || matches!(polled, Poll::Ready(Err(_))) {
            self.cancel.cancel();
        }
        polled
    }
}

#[cfg(test)]
mod tests;
