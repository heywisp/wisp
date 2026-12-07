use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest, ServerResult,
};
use rmcp::service::{PeerRequestOptions, RequestHandle, RoleClient, RunningService};
use rmcp::transport::common::http_header::HEADER_SESSION_ID;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;
use wisp_protocol::{ContentBlock, ImageSource, ImageType};

use super::{Bridge, NOT_LISTED, NOT_TEXT, PROMPT_ENDED, listed};
use crate::acp::wire;
use crate::session::REDACTED;
use crate::tool::{ToolEntry, Toolbox, testkit};

const WAIT: Duration = Duration::from_secs(5);
const TRIP: Duration = Duration::from_secs(1);
const QUIET: Duration = Duration::from_millis(50);
const POLL: Duration = Duration::from_millis(5);
const ACCEPT_MCP: &str = "application/json, text/event-stream";

fn http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn bearer_token(entry: &wire::McpServerHttp) -> String {
    entry
        .headers
        .first()
        .and_then(|header| header.value.expose().strip_prefix("Bearer "))
        .unwrap()
        .to_owned()
}

fn auth_header(entry: &wire::McpServerHttp) -> String {
    entry.headers.first().unwrap().value.expose().to_owned()
}

async fn connect(entry: &wire::McpServerHttp) -> RunningService<RoleClient, ()> {
    let config = StreamableHttpClientTransportConfig::with_uri(entry.url.clone())
        .auth_header(bearer_token(entry));
    let transport = StreamableHttpClientTransport::with_client(http_client(), config);
    ().serve(transport).await.unwrap()
}

async fn start_call(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    arguments: Option<Map<String, Value>>,
) -> RequestHandle<RoleClient> {
    let mut params = CallToolRequestParams::new(name);
    if let Some(arguments) = arguments {
        params = params.with_arguments(arguments);
    }
    let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
    client
        .send_cancellable_request(request, PeerRequestOptions::no_options())
        .await
        .unwrap()
}

async fn await_call(handle: RequestHandle<RoleClient>) -> CallToolResult {
    let response = tokio::time::timeout(WAIT, handle.await_response())
        .await
        .unwrap()
        .unwrap();
    let ServerResult::CallToolResult(result) = response else {
        panic!("expected call tool result");
    };
    result
}

async fn wait_queued(bridge: &Bridge, count: usize) {
    tokio::time::timeout(WAIT, async {
        while bridge.calls.len() < count {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap();
}

async fn assert_queue_empty(bridge: &mut Bridge) {
    assert!(
        tokio::time::timeout(QUIET, bridge.next_call())
            .await
            .is_err()
    );
}

fn entry_names(entries: &[ToolEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.spec().name.as_str()).collect()
}

fn secret_entries() -> (ToolEntry, ToolEntry) {
    let toolbox = testkit::start(
        vec![testkit::secret_source()],
        &[wisp_plugin_secret::NAME, wisp_plugin_secret::keep::NAME],
    );
    let ask = toolbox.get(wisp_plugin_secret::NAME).cloned().unwrap();
    let keep = toolbox
        .get(wisp_plugin_secret::keep::NAME)
        .cloned()
        .unwrap();
    (ask, keep)
}

fn renamed_entry(name: &str) -> ToolEntry {
    let base = testkit::entry("echo");
    let mut spec = base.spec().clone();
    spec.name = name.to_owned();
    let plugin_tool = base.tool();
    ToolEntry::plugin(
        spec,
        base.meta().clone(),
        base.system_line(),
        base.context_line(),
        plugin_tool.id(),
        Vec::new(),
        false,
        plugin_tool.plugin().clone(),
        plugin_tool.host().clone(),
    )
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    auth: Option<&str>,
    host: Option<&str>,
    origin: Option<&str>,
    body: &Value,
) -> (StatusCode, Vec<u8>) {
    let mut request = http
        .post(url)
        .header(ACCEPT, ACCEPT_MCP)
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body).unwrap());
    if let Some(auth) = auth {
        request = request.header(AUTHORIZATION, auth);
    }
    if let Some(host) = host {
        request = request.header(HOST, host);
    }
    if let Some(origin) = origin {
        request = request.header(ORIGIN, origin);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap().to_vec();
    (status, bytes)
}

#[tokio::test]
async fn admission_refuses_a_missing_or_wrong_key_host_or_origin_and_an_earlier_starts_key() {
    let first = Bridge::start(vec![testkit::entry("echo")]).await.unwrap();
    let first_entry = first.entry();
    let first_auth = auth_header(&first_entry);
    let first_generation = first.generation();
    let first_token = bearer_token(&first_entry);
    assert_eq!(first_token.len(), 64);
    assert!(
        first_token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let wire_json = serde_json::to_value(&first_entry).unwrap();
    assert_eq!(wire_json["type"], "http");
    assert_eq!(wire_json["name"], "wisp");
    assert_eq!(wire_json["url"], first_entry.url);
    assert_eq!(wire_json["headers"].as_array().unwrap().len(), 1);
    assert_eq!(wire_json["headers"][0]["name"], "Authorization");
    assert!(
        wire_json["headers"][0]["value"]
            .as_str()
            .unwrap()
            .starts_with("Bearer ")
    );
    let debug = format!("{first_entry:?}");
    assert!(!debug.contains(&first_token));
    assert!(!debug.contains("Bearer "));
    assert!(debug.contains("<redacted>"));
    first.close().await;

    let mut bridge = Bridge::start(vec![testkit::entry("echo")]).await.unwrap();
    assert!(bridge.generation() > first_generation);
    let entry = bridge.entry();
    let valid_auth = auth_header(&entry);
    let wrong_auth = format!("Bearer {}", "0".repeat(64));
    let http = http_client();

    let list_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
    });
    let call_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "echo",
            "arguments": { "text": "hello" },
        },
    });

    for body in [&list_body, &call_body] {
        for auth in [None, Some(wrong_auth.as_str()), Some(first_auth.as_str())] {
            let (status, bytes) = post_json(&http, &entry.url, auth, None, None, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(bytes.is_empty());
        }

        let (status, bytes) = post_json(
            &http,
            &entry.url,
            Some(&valid_auth),
            Some("evil.example:80"),
            None,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!String::from_utf8_lossy(&bytes).contains("echo"));

        let (status, bytes) = post_json(
            &http,
            &entry.url,
            Some(&valid_auth),
            Some("127.0.0.1:1"),
            None,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!String::from_utf8_lossy(&bytes).contains("echo"));

        let loopback_origin = format!("http://{}", bridge.addr);
        for origin in ["https://evil.example", loopback_origin.as_str()] {
            let (status, bytes) = post_json(
                &http,
                &entry.url,
                Some(&valid_auth),
                None,
                Some(origin),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(!String::from_utf8_lossy(&bytes).contains("echo"));
        }

        let other_url = entry.url.replace("/mcp", "/other");
        let (status, bytes) =
            post_json(&http, &other_url, Some(&valid_auth), None, None, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(bytes.is_empty());
    }

    assert_queue_empty(&mut bridge).await;
    bridge.close().await;
}

#[tokio::test]
async fn the_list_is_the_enabled_sent_tools_less_three_sorted_and_pinned() {
    let snap = testkit::entry("snap");
    let echo = testkit::entry("echo");
    let fetch = testkit::entry("fetch");
    let confirm = testkit::entry("confirm");
    let sleep = testkit::entry("sleep");
    let web_search = renamed_entry(crate::search::WEB_SEARCH);
    let (ask_secret, keep_secret) = secret_entries();

    let mut toolbox = Toolbox::new([
        snap.clone(),
        echo.clone(),
        fetch.clone(),
        confirm.clone(),
        sleep.clone(),
        web_search.clone(),
        keep_secret.clone(),
        ask_secret.clone(),
    ]);
    toolbox.set_enabled("confirm", false);

    let sent = [
        snap.spec().clone(),
        web_search.spec().clone(),
        echo.spec().clone(),
        keep_secret.spec().clone(),
        confirm.spec().clone(),
        ask_secret.spec().clone(),
        fetch.spec().clone(),
    ];

    let pinned = listed(&toolbox, &sent);
    assert_eq!(entry_names(&pinned), ["echo", "fetch", "snap"]);

    let mut ask_disabled = toolbox.clone();
    ask_disabled.set_enabled(wisp_plugin_secret::NAME, false);
    assert!(ask_disabled.is_enabled(wisp_plugin_secret::keep::NAME));
    let without_ask = listed(&ask_disabled, &sent);
    assert_eq!(entry_names(&without_ask), ["echo", "fetch", "snap"]);

    let mut ask_held = toolbox.clone();
    ask_held.hold(wisp_plugin_secret::NAME);
    ask_held.set_enabled(wisp_plugin_secret::NAME, false);
    assert!(ask_held.get(wisp_plugin_secret::NAME).is_none());
    assert!(ask_held.is_enabled(wisp_plugin_secret::keep::NAME));
    let with_ask_held = listed(&ask_held, &sent);
    assert_eq!(entry_names(&with_ask_held), ["echo", "fetch", "snap"]);

    let mut bridge = Bridge::start(pinned).await.unwrap();
    let mut client = connect(&bridge.entry()).await;

    let tools = client.list_all_tools().await.unwrap();
    let expected = [&echo, &fetch, &snap];
    assert_eq!(tools.len(), expected.len());
    for (tool, entry) in tools.iter().zip(expected) {
        assert_eq!(tool.name.as_ref(), entry.spec().name);
        assert_eq!(
            tool.description.as_deref(),
            Some(entry.spec().description.as_str())
        );
        assert_eq!(
            Value::Object(tool.input_schema.as_ref().clone()),
            entry.spec().input_schema
        );
    }

    toolbox.set_enabled("echo", false);
    toolbox.set_enabled("confirm", true);
    client.clear_response_cache().await;
    let after = client.list_all_tools().await.unwrap();
    assert_eq!(after, tools);

    let unlisted = client
        .call_tool(CallToolRequestParams::new("sleep"))
        .await
        .unwrap();
    assert_eq!(unlisted.is_error, Some(true));
    assert_eq!(unlisted.content.len(), 1);
    assert_eq!(
        unlisted.content[0].as_text().unwrap().text,
        format!("sleep {NOT_LISTED}")
    );
    assert_queue_empty(&mut bridge).await;

    let _ = client.close().await;
    bridge.close().await;
}

#[tokio::test]
async fn cancellation_and_a_deleted_session_trip_tokens_and_skip_cancelled_calls() {
    let mut bridge = Bridge::start(vec![testkit::entry("echo"), testkit::entry("fetch")])
        .await
        .unwrap();
    let entry = bridge.entry();
    let valid_auth = auth_header(&entry);
    let mut client = connect(&entry).await;

    let queued = start_call(&client, "echo", None).await;
    wait_queued(&bridge, 1).await;
    queued.cancel(None).await.unwrap();
    client.clear_response_cache().await;
    let _ = client.list_all_tools().await.unwrap();

    let second = start_call(&client, "fetch", None).await;
    let call = tokio::time::timeout(WAIT, bridge.next_call())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(call.name, "fetch");
    assert_eq!(call.generation, bridge.generation());
    assert!(!call.cancel.is_cancelled());
    second.cancel(None).await.unwrap();
    tokio::time::timeout(WAIT, call.cancel.cancelled())
        .await
        .unwrap();

    let _third = start_call(&client, "echo", None).await;
    let active = tokio::time::timeout(WAIT, bridge.next_call())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.name, "echo");
    let session_id = active.session_id.as_deref().unwrap();
    assert!(!active.cancel.is_cancelled());

    let delete = http_client()
        .delete(&entry.url)
        .header(AUTHORIZATION, valid_auth)
        .header(HEADER_SESSION_ID, session_id)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), StatusCode::ACCEPTED);

    tokio::time::timeout(TRIP, active.cancel.cancelled())
        .await
        .unwrap();

    let _ = client.close_with_timeout(Duration::from_secs(1)).await;
    bridge.close().await;
}

#[tokio::test]
async fn close_refuses_the_old_port_and_prompt_end_answers_each_queued_call_once() {
    let mut bridge = Bridge::start(vec![testkit::entry("echo"), testkit::entry("fetch")])
        .await
        .unwrap();
    let entry = bridge.entry();
    let addr = bridge.addr;
    let client = connect(&entry).await;

    let first = start_call(&client, "echo", None).await;
    let second = start_call(&client, "fetch", None).await;
    wait_queued(&bridge, 2).await;

    bridge.end_prompt();
    assert!(bridge.calls.is_empty());
    bridge.end_prompt();
    assert_queue_empty(&mut bridge).await;

    for handle in [first, second] {
        let result = await_call(handle).await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.content.len(), 1);
        assert_eq!(result.content[0].as_text().unwrap().text, PROMPT_ENDED);
    }

    bridge.close().await;
    assert!(TcpStream::connect(addr).await.is_err());
    assert!(http_client().post(&entry.url).send().await.is_err());
    drop(client);
}

#[tokio::test]
async fn results_mask_held_values_and_turn_non_text_parts_into_the_fixed_line() {
    const CANARY: &str = "bridge-secret-canary-0123456789";
    crate::session::register_secrets([CANARY.to_owned()]);

    let mut bridge = Bridge::start(vec![testkit::entry("echo")]).await.unwrap();
    let entry = bridge.entry();
    let mut client = connect(&entry).await;

    let mut arguments = Map::new();
    arguments.insert("text".to_owned(), Value::String("ping".to_owned()));
    let error_handle = start_call(&client, "echo", Some(arguments)).await;
    let call = tokio::time::timeout(WAIT, bridge.next_call())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(call.name, "echo");
    assert_eq!(call.tool.spec().name, "echo");
    assert_eq!(
        call.arguments.get("text"),
        Some(&Value::String("ping".to_owned()))
    );
    call.answer(
        &[
            ContentBlock::Text {
                text: format!("leaked {CANARY} here"),
            },
            ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: ImageType::Png,
                    data: Arc::from("AAAA"),
                },
            },
        ],
        true,
    );

    let result = await_call(error_handle).await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.content.len(), 2);
    let masked = &result.content[0].as_text().unwrap().text;
    assert!(!masked.contains(CANARY));
    assert_eq!(*masked, format!("leaked {REDACTED} here"));
    assert_eq!(result.content[1].as_text().unwrap().text, NOT_TEXT);

    let ok_handle = start_call(&client, "echo", None).await;
    let call = tokio::time::timeout(WAIT, bridge.next_call())
        .await
        .unwrap()
        .unwrap();
    let key = bearer_token(&entry);
    call.answer(
        &[ContentBlock::Text {
            text: format!("token {key} ok"),
        }],
        false,
    );

    let result = await_call(ok_handle).await;
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.content.len(), 1);
    let masked_key = &result.content[0].as_text().unwrap().text;
    assert!(!masked_key.contains(&key));
    assert_eq!(*masked_key, format!("token {REDACTED} ok"));

    let _ = client.close().await;
    bridge.close().await;
}

#[tokio::test]
async fn a_dropped_bridge_refuses_its_key_at_once() {
    let bridge = Bridge::start(vec![testkit::entry("echo")]).await.unwrap();
    let entry = bridge.entry();
    let auth = auth_header(&entry);
    let addr = bridge.addr;
    drop(bridge);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let sent = http_client()
        .post(&entry.url)
        .header(ACCEPT, ACCEPT_MCP)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, auth)
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await;
    if let Ok(response) = sent {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    tokio::time::timeout(WAIT, async {
        while TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn close_returns_within_the_drain_limit_when_a_request_stalls() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bridge = Bridge::start(vec![testkit::entry("echo")]).await.unwrap();
    let entry = bridge.entry();
    let mut stalled = TcpStream::connect(bridge.addr).await.unwrap();
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\nAccept: {ACCEPT_MCP}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n",
        bridge.addr,
        auth_header(&entry)
    );
    stalled.write_all(head.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    tokio::time::timeout(WAIT, async {
        let mut buf = [0u8; 256];
        while !String::from_utf8_lossy(&seen).contains("100 Continue") {
            let n = stalled.read(&mut buf).await.unwrap();
            assert!(n > 0);
            seen.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), bridge.close())
        .await
        .unwrap();
    drop(stalled);
}
