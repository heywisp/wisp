use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::pending;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::Stream;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientJsonRpcMessage,
    ContentBlock as McpContentBlock, Extensions, Implementation, ListToolsResult,
    PaginatedRequestParams, RequestId, ServerCapabilities, ServerConfig, ServerJsonRpcMessage,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::common::http_header::HEADER_SESSION_ID;
use rmcp::transport::streamable_http_server::session::local::{
    LocalSessionManager, LocalSessionManagerError,
};
use rmcp::transport::streamable_http_server::session::{
    ServerSseMessage, SessionId, SessionManager,
};
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use wisp_protocol::{ContentBlock, Secret};
use wisp_tool_text::question::SECRET_CAPABILITY;

use super::{lock, wire};
use crate::tool::{ToolEntry, ToolSpec, Toolbox};

pub(crate) const NOT_TEXT: &str = "Wisp left out a part of this result that isn't text.";
pub(crate) const PROMPT_ENDED: &str = "The turn ended before Wisp ran this call.";
pub(crate) const NOT_LISTED: &str = "isn't one of the Wisp tools this chat offers.";

const MCP_PATH: &str = "/mcp";
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(1);
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn listed(toolbox: &Toolbox, sent: &[ToolSpec]) -> Vec<ToolEntry> {
    let all_names: BTreeSet<String> = toolbox
        .names()
        .into_iter()
        .chain(toolbox.held_names())
        .collect();
    let secret_plugin = toolbox
        .provider_in(SECRET_CAPABILITY, &all_names)
        .and_then(|name| toolbox.get(name).or_else(|| toolbox.held_tool(name)))
        .map(|entry| entry.tool().id());
    let mut entries: Vec<ToolEntry> = sent
        .iter()
        .filter(|spec| spec.name != crate::search::WEB_SEARCH)
        .filter(|spec| toolbox.is_enabled(&spec.name))
        .filter_map(|spec| toolbox.get(&spec.name))
        .filter(|entry| Some(entry.tool().id()) != secret_plugin)
        .cloned()
        .collect();
    entries.sort_by(|a, b| a.spec().name.cmp(&b.spec().name));
    entries.dedup_by(|a, b| a.spec().name == b.spec().name);
    entries
}

pub(crate) struct BridgeCall {
    pub(crate) session_id: Option<String>,
    pub(crate) request_id: RequestId,
    pub(crate) generation: u64,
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
    addr: SocketAddr,
    key: Secret,
    digest: Arc<Mutex<Option<[u8; 32]>>>,
    generation: u64,
    cancel: CancellationToken,
    calls: mpsc::UnboundedReceiver<BridgeCall>,
    task: Option<JoinHandle<()>>,
}

impl Bridge {
    pub(crate) async fn start(listed: Vec<ToolEntry>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;

        let random = crate::secrets::random_bytes::<32>();
        let key = Secret::new(wisp_plugin_api::hex::encode(&random));
        crate::session::register_secrets([key.expose().to_owned()]);
        let digest_bytes: [u8; 32] = Sha256::digest(key.expose().as_bytes()).into();
        let digest = Arc::new(Mutex::new(Some(digest_bytes)));
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);

        let cancel = CancellationToken::new();
        let (calls_tx, calls_rx) = mpsc::unbounded_channel();
        let sessions = Arc::new(BridgeSessions::new(cancel.child_token()));
        let tools = Arc::new(listed.into_iter().map(pin_tool).collect());
        let handler = BridgeHandler {
            tools,
            calls: calls_tx,
            sessions: Arc::clone(&sessions),
            generation,
        };
        let config = StreamableHttpServerConfig::default()
            .with_allowed_hosts([addr.to_string()])
            .enforce_origin_validation()
            .with_cancellation_token(cancel.child_token());
        let service = StreamableHttpService::new(move || Ok(handler.clone()), sessions, config);
        let service = Arc::new(service);
        let task = tokio::spawn(serve(
            listener,
            Arc::clone(&digest),
            service,
            cancel.clone(),
        ));

        Ok(Self {
            addr,
            key,
            digest,
            generation,
            cancel,
            calls: calls_rx,
            task: Some(task),
        })
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn entry(&self) -> wire::McpServerHttp {
        wire::McpServerHttp {
            kind: "http".to_owned(),
            name: "wisp".to_owned(),
            url: format!("http://{}{MCP_PATH}", self.addr),
            headers: vec![wire::McpHttpHeader {
                name: "Authorization".to_owned(),
                value: Secret::new(format!("Bearer {}", self.key.expose())),
            }],
        }
    }

    pub(crate) async fn next_call(&mut self) -> Option<BridgeCall> {
        while let Some(call) = self.calls.recv().await {
            if !call.cancel.is_cancelled() {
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
        *lock(&self.digest) = None;
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        *lock(&self.digest) = None;
        self.cancel.cancel();
    }
}

type BridgeService = StreamableHttpService<BridgeHandler, BridgeSessions>;

struct BridgeSessions {
    inner: LocalSessionManager,
    tokens: Mutex<BTreeMap<String, CancellationToken>>,
    root: CancellationToken,
}

impl BridgeSessions {
    fn new(root: CancellationToken) -> Self {
        let mut inner = LocalSessionManager::default();
        inner.session_config.keep_alive = None;
        Self {
            inner,
            tokens: Mutex::new(BTreeMap::new()),
            root,
        }
    }

    fn token(&self, session_id: &str) -> Option<CancellationToken> {
        lock(&self.tokens).get(session_id).cloned()
    }
}

impl SessionManager for BridgeSessions {
    type Error = LocalSessionManagerError;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let (id, transport) = self.inner.create_session().await?;
        lock(&self.tokens).insert(id.as_ref().to_owned(), self.root.child_token());
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.inner.initialize_session(id, message).await
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        self.inner.has_session(id).await
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let token = lock(&self.tokens).remove(id.as_ref());
        if let Some(token) = token {
            token.cancel();
        }
        self.inner.close_session(id).await
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.create_stream(id, message).await
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.inner.accept_message(id, message).await
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.create_standalone_stream(id).await
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.resume(id, last_event_id).await
    }
}

#[derive(Clone)]
struct BridgeHandler {
    tools: Arc<Vec<(ToolEntry, Tool)>>,
    calls: mpsc::UnboundedSender<BridgeCall>,
    sessions: Arc<BridgeSessions>,
    generation: u64,
}

impl ServerHandler for BridgeHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("wisp", env!("CARGO_PKG_VERSION")))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools
            .iter()
            .find(|(_, tool)| tool.name.as_ref() == name)
            .map(|(_, tool)| tool.clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.tools.iter().map(|(_, tool)| tool.clone()).collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        let Some((entry, _)) = self.tools.iter().find(|(t, _)| t.spec().name == name) else {
            let result = CallToolResult::error(vec![McpContentBlock::text(not_listed(&name))]);
            return Ok(CallToolResponse::Complete(result));
        };
        let session_id = session_id(&context.extensions);
        let mut session_cancel = None;
        if let Some(id) = session_id.as_deref() {
            let Some(token) = self.sessions.token(id) else {
                return Err(ErrorData::internal_error("", None));
            };
            session_cancel = Some(token);
        }
        let cancel = context.ct.child_token();
        let ended = session_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled);
        if cancel.is_cancelled() || ended {
            cancel.cancel();
            return Err(ErrorData::internal_error("", None));
        }
        let (answer_tx, answer_rx) = oneshot::channel();
        let call = BridgeCall {
            session_id,
            request_id: context.id,
            generation: self.generation,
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
            () = wait_cancelled(session_cancel.as_ref()) => {
                cancel.cancel();
                Err(ErrorData::internal_error("", None))
            }
            answer = answer_rx => match answer {
                Ok(result) => Ok(CallToolResponse::Complete(result)),
                Err(_) => Err(ErrorData::internal_error("", None)),
            },
        }
    }
}

fn session_id(extensions: &Extensions) -> Option<String> {
    extensions
        .get::<hyper::http::request::Parts>()?
        .headers
        .get(HEADER_SESSION_ID)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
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

fn not_listed(name: &str) -> String {
    format!("{name} {NOT_LISTED}")
}

async fn wait_cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => pending().await,
    }
}

fn authorized(headers: &HeaderMap, expected: &Mutex<Option<[u8; 32]>>) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (Some(header), None) = (values.next(), values.next()) else {
        return false;
    };
    let Ok(value) = header.to_str() else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    let candidate: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    lock(expected)
        .as_ref()
        .is_some_and(|digest| digest == &candidate)
}

fn empty(code: StatusCode) -> Response<BoxBody<Bytes, Infallible>> {
    let mut response = Response::new(Empty::new().boxed());
    *response.status_mut() = code;
    response
}

async fn route(
    request: Request<Incoming>,
    digest: &Mutex<Option<[u8; 32]>>,
    service: &BridgeService,
) -> Response<BoxBody<Bytes, Infallible>> {
    if !authorized(request.headers(), digest) {
        return empty(StatusCode::UNAUTHORIZED);
    }
    if request.uri().path() != MCP_PATH {
        return empty(StatusCode::NOT_FOUND);
    }
    service.handle(request).await
}

async fn serve(
    listener: TcpListener,
    digest: Arc<Mutex<Option<[u8; 32]>>>,
    service: Arc<BridgeService>,
    cancel: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let digest = Arc::clone(&digest);
                    let service = Arc::clone(&service);
                    let conn_cancel = cancel.child_token();
                    connections.spawn(serve_connection(stream, digest, service, conn_cancel));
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

async fn serve_connection(
    stream: TcpStream,
    digest: Arc<Mutex<Option<[u8; 32]>>>,
    service: Arc<BridgeService>,
    cancel: CancellationToken,
) {
    let handler = service_fn(move |request| {
        let digest = Arc::clone(&digest);
        let service = Arc::clone(&service);
        async move { Ok::<_, Infallible>(route(request, &digest, &service).await) }
    });
    let conn = http1::Builder::new().serve_connection(TokioIo::new(stream), handler);
    tokio::pin!(conn);
    tokio::select! {
        _ = &mut conn => {}
        () = cancel.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN, &mut conn).await;
        }
    }
}

#[cfg(test)]
mod tests;
