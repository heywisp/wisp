#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    reason = "ACP link tests fail on any setup or protocol error"
)]

use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::path::Path;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use wisp_core::acp::wire::{self, ChunkContent, PromptBlock, SessionUpdate, StopReason, TextBlock};
use wisp_core::acp::{
    AGY_NOT_FOUND, AUTH_REQUIRED, AcpError, Event, Launch, Link, OpenSource, SLOW_START,
    START_LIMIT, UnknownKind, extra_fields, process_env, unknown_record, update_of,
};
use wisp_protocol::ExitStatus;
use wisp_protocol::log::JsonType;

#[path = "support/acp_unknowns.rs"]
mod acp_unknowns;

const BIN: &str = env!("CARGO_BIN_EXE_acp-test-agent");

const APPROVED_ENV: [&str; 19] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

fn alive(pid: i32) -> bool {
    Pid::from_raw(pid).is_some_and(|pid| test_kill_process(pid) != Err(Errno::SRCH))
}

fn scenario(name: &str) -> (TempDir, Launch) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("acp-scenario"), name).unwrap();
    let mut launch = Launch::agy(dir.path());
    launch.program = Some(BIN.into());
    (dir, launch)
}

fn minimal_env(name: &str) -> Option<OsString> {
    match name {
        "PATH" => Some(OsString::from("/usr/bin:/bin")),
        "LANG" => Some(OsString::from("C.UTF-8")),
        _ => None,
    }
}

async fn start_agent(name: &str) -> (TempDir, Link, mpsc::UnboundedReceiver<Event>) {
    let (dir, launch) = scenario(name);
    let (tx, events) = mpsc::unbounded_channel();
    let link = Link::start(launch, minimal_env, tx).await.unwrap();
    (dir, link, events)
}

async fn ready_agent(name: &str) -> (TempDir, Link, mpsc::UnboundedReceiver<Event>) {
    let (dir, link, mut events) = start_agent(name).await;
    drain(&mut events);
    link.open(None).await.unwrap();
    drain(&mut events);
    (dir, link, events)
}

fn received(dir: &TempDir) -> Vec<Value> {
    fs::read_to_string(dir.path().join("acp-received.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn read_pid(dir: &TempDir) -> Option<i32> {
    fs::read_to_string(dir.path().join("acp-agent.pid"))
        .ok()
        .filter(|text| text.ends_with('\n'))
        .and_then(|text| text.trim().parse().ok())
}

async fn wait_until<T>(limit: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn text_prompt(text: &str) -> Vec<PromptBlock> {
    vec![PromptBlock::Text {
        text: text.to_owned(),
    }]
}

fn drain(events: &mut mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(event) = events.try_recv() {
        out.push(event);
    }
    out
}

async fn recv_with_prompt<F: Future + Unpin>(
    prompt: &mut F,
    events: &mut mpsc::UnboundedReceiver<Event>,
) -> Option<Event> {
    tokio::select! {
        biased;
        _ = prompt => None,
        event = events.recv() => event,
    }
}

async fn collect_asks<F: Future + Unpin>(
    prompt: &mut F,
    events: &mut mpsc::UnboundedReceiver<Event>,
    count: usize,
) -> Vec<(Value, Box<wire::PermissionRequest>)> {
    let mut asks = Vec::new();
    while asks.len() < count {
        let Some(event) = recv_with_prompt(prompt, events).await else {
            break;
        };
        if let Event::Permission { id, request } = event {
            asks.push((id, request));
        }
    }
    asks
}

fn no_permissions(events: &[Event]) -> bool {
    events
        .iter()
        .all(|e| !matches!(e, Event::Permission { .. }))
}

async fn wait_method<F: Future + Unpin>(
    dir: &TempDir,
    method: &str,
    limit: Duration,
    pending: &mut F,
) {
    let recorded = tokio::select! {
        _ = pending => false,
        () = wait_until(limit, || {
            received(dir)
                .iter()
                .any(|f| f["method"] == method)
                .then_some(())
        }) => true,
    };
    assert!(recorded);
}

async fn wait_init<F: Future + Unpin>(dir: &TempDir, limit: Duration, start: &mut F) {
    wait_method(dir, "initialize", limit, start).await;
}

fn rec(kind: &str, request: bool, count: usize, types: &[&str], replay: bool) -> Value {
    json!({"kind": kind, "request": request, "count": count, "types": types, "replay": replay})
}

fn unk(
    kind: &str,
    request: bool,
    count: usize,
    types: &[&str],
    replay: bool,
) -> (Option<&'static str>, Value) {
    (None, rec(kind, request, count, types, replay))
}

fn unknown_records(events: &[Event]) -> Vec<(Option<&'static str>, Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Unknown {
                kind,
                request,
                replay,
                known_method,
                raw,
            } => Some((
                *known_method,
                serde_json::to_value(unknown_record(*kind, *request, *replay, raw)).unwrap(),
            )),
            _ => None,
        })
        .collect()
}

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/acp-v1")
        .join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn check_outbound(sent: &Value, name: &str, edit: impl FnOnce(&mut Value)) {
    let mut spec = fixture(name);
    edit(&mut spec);
    assert_eq!(sent, &spec, "{name}");
}

fn check_reply(frames: &[Value], id: Value, outcome: &str) {
    let reply = frames
        .iter()
        .find(|f| f["id"] == id && f.get("result").is_some())
        .unwrap();
    check_outbound(
        reply,
        &format!("session_request_permission_response_{outcome}"),
        |spec| spec["id"] = id,
    );
}

fn result_replies(frames: Vec<Value>) -> Vec<Value> {
    frames
        .into_iter()
        .filter(|frame| frame.get("result").is_some())
        .collect()
}

fn start_pending<F: Future>(future: F) {
    let mut cx = Context::from_waker(Waker::noop());
    assert!(std::pin::pin!(future).poll(&mut cx).is_pending());
}

fn remove_pointer(root: &mut Value, pointer: &str) -> Value {
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let target = if parent.is_empty() {
        root
    } else {
        root.pointer_mut(parent).unwrap()
    };
    target.as_object_mut().unwrap().remove(key).unwrap()
}

fn extract_extras(projected: &mut Value, extra_paths: &[&str]) -> Vec<Value> {
    let mut expected = Vec::new();
    for path in extra_paths {
        let value = remove_pointer(projected, path);
        if path.ends_with("/_meta")
            && let Value::Object(meta) = value
        {
            expected.extend(meta.into_values());
        } else {
            expected.push(value);
        }
    }
    expected
}

fn strip_unset(encoded: &mut Value, raw: &Value) {
    match (encoded, raw) {
        (Value::Object(enc), Value::Object(raw)) => {
            enc.retain(|k, v| raw.contains_key(k) || !v.is_null());
            for (k, v) in enc {
                if let Some(raw_v) = raw.get(k) {
                    strip_unset(v, raw_v);
                }
            }
        }
        (Value::Array(enc), Value::Array(raw)) => {
            for (enc_v, raw_v) in enc.iter_mut().zip(raw) {
                strip_unset(enc_v, raw_v);
            }
        }
        _ => {}
    }
}

fn check_fixture<T: DeserializeOwned + Serialize>(
    name: &str,
    member: &str,
    extra_paths: &[&str],
    defaults: &[(&str, Value)],
) -> T {
    let raw = fixture(name)[member].clone();
    let typed: T = serde_json::from_value(raw.clone()).unwrap();
    let mut encoded = serde_json::to_value(&typed).unwrap();
    let mut projected = raw.clone();
    let expected = extract_extras(&mut projected, extra_paths);
    assert_eq!(extra_fields(&raw, &encoded), expected, "{name}");
    for (path, default) in defaults {
        assert_eq!(
            remove_pointer(&mut encoded, path),
            *default,
            "{name} {path}"
        );
    }
    strip_unset(&mut encoded, &projected);
    assert_eq!(encoded, projected, "{name}");
    typed
}

fn option_pairs(req: &wire::PermissionRequest) -> Vec<(&str, &str)> {
    req.options
        .iter()
        .map(|o| (o.option_id.as_str(), o.kind.as_str()))
        .collect()
}

#[tokio::test]
async fn handshake_argv_cwd_and_env_allow_list() {
    let (dir, mut launch) = scenario("env-markers");
    let servers = fixture("session_new_request")["params"]["mcpServers"].clone();
    launch.mcp_servers = servers.as_array().unwrap().clone();
    let mut asked = Vec::new();
    let (tx, mut events) = mpsc::unbounded_channel();
    let link = Link::start(
        launch,
        |name| {
            asked.push(name.to_owned());
            Some(OsString::from(format!("marker-{name}")))
        },
        tx,
    )
    .await
    .unwrap();
    assert_eq!(asked, APPROVED_ENV);
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    assert!(process_env("CARGO_MANIFEST_DIR").is_none());
    assert_eq!(
        fs::read_to_string(dir.path().join("acp-env-extra"))
            .unwrap()
            .trim(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("acp-env-job"))
            .unwrap()
            .trim(),
        "1"
    );
    assert!(link.supports_images());
    assert_eq!(
        unknown_records(&drain(&mut events)),
        [unk(
            "unknown_field",
            false,
            5,
            &["bool", "array", "object"],
            false,
        )]
    );

    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    let opened = link.open(None).await.unwrap();
    assert_eq!(opened.source, OpenSource::New);
    assert_eq!(opened.session_id, "sess_abc123def456");
    assert!(opened.config_options.is_some());
    assert!(
        link.set_option("mode", "code")
            .await
            .unwrap()
            .config_options
            .is_empty()
    );
    link.close().await;
    assert!(!alive(pid));

    let frames = received(&dir);
    check_outbound(&frames[0], "initialize_request", |spec| {
        spec["id"] = json!(1);
        spec["params"]["clientCapabilities"] = json!({});
        spec["params"]["clientInfo"] = json!({
            "name": "wisp",
            "version": wisp_core::version::wisp_version(),
        });
    });
    check_outbound(&frames[1], "session_new_request", |spec| {
        spec["id"] = json!(2);
        spec["params"]["cwd"] = json!(dir.path());
    });
    check_outbound(&frames[2], "session_set_config_option_request", |spec| {
        spec["id"] = json!(3);
    });

    let fake_home = tempfile::tempdir().unwrap();
    let local_bin = fake_home.path().join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    let agy = local_bin.join("agy");
    std::os::unix::fs::symlink(BIN, &agy).unwrap();
    let fallback = tempfile::tempdir().unwrap();
    fs::write(fallback.path().join("acp-scenario"), "hello").unwrap();
    let home = fake_home.path().as_os_str().to_owned();
    let env = |name: &str| match name {
        "PATH" => Some(OsString::new()),
        "HOME" => Some(home.clone()),
        _ => None,
    };
    let launch = Launch::agy(fallback.path());
    let (tx, _events) = mpsc::unbounded_channel();
    let link = Link::start(launch.clone(), env, tx).await.unwrap();
    assert_eq!(
        fs::read_to_string(fallback.path().join("acp-env-job"))
            .unwrap()
            .trim(),
        "1"
    );
    link.close().await;

    fs::remove_file(&agy).unwrap();
    let (tx, _events) = mpsc::unbounded_channel();
    let err = Link::start(launch, env, tx).await.err().unwrap();
    assert_eq!(err, AcpError::NotFound);
    assert_eq!(err.to_string(), AGY_NOT_FOUND);
    assert_eq!(
        err.to_string(),
        "Wisp couldn't find agy on PATH or in ~/.local/bin. Install Antigravity, then send again."
    );
}

#[tokio::test]
async fn unsupported_version_is_refused_and_stops_process() {
    let (dir, launch) = scenario("version-2");
    let (tx, _events) = mpsc::unbounded_channel();
    let err = Link::start(launch, minimal_env, tx).await.err().unwrap();
    assert_eq!(err, AcpError::UnsupportedVersion(2));
    assert_eq!(
        err.to_string(),
        "This Antigravity speaks ACP version 2; Wisp speaks version 1."
    );
    assert!(!alive(read_pid(&dir).unwrap()));
}

#[tokio::test]
async fn prompt_frames_arrive_in_order_with_stop_reason() {
    let (dir, mut link, mut events) = ready_agent("hello").await;
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    assert_eq!(
        link.prompt(text_prompt(
            "Can you analyze this code for potential issues?"
        ))
        .await
        .unwrap()
        .stop_reason,
        StopReason::EndTurn
    );
    let seen = drain(&mut events);
    let updates: Vec<Value> = seen
        .iter()
        .filter_map(|e| match e {
            Event::Update {
                update,
                replay: false,
                in_prompt: true,
            } => Some(serde_json::to_value(update).unwrap()["sessionUpdate"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        [
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
            "plan",
            "usage_update",
            "session_info_update",
            "config_option_update",
        ]
    );
    assert!(matches!(
        &seen[0],
        Event::Update {
            update: SessionUpdate::AgentThoughtChunk {
                content: ChunkContent::Text(TextBlock::Text { text }),
            },
            replay: false,
            in_prompt: true,
        } if text == "thinking"
    ));
    assert_eq!(
        unknown_records(&seen),
        [
            unk("unknown_field", false, 1, &["string"], false),
            unk("unknown_field", false, 1, &["string"], false),
            unk("unknown_field", false, 2, &["string", "array"], false),
        ]
    );
    link.close().await;
    assert!(!alive(pid));
    check_outbound(&received(&dir)[2], "session_prompt_request", |spec| {
        spec["id"] = json!(3);
        spec["params"]["prompt"].as_array_mut().unwrap().truncate(1);
    });
}

#[tokio::test]
async fn unknown_kind_nested_field_and_method_are_reported_and_refused() {
    let (dir, mut link, mut events) = start_agent("unknown-and-method").await;
    link.open(None).await.unwrap();
    link.set_option("mode", "code").await.unwrap();
    assert_eq!(
        link.prompt(text_prompt("probe")).await.unwrap().stop_reason,
        StopReason::EndTurn
    );
    let seen = drain(&mut events);
    assert_eq!(
        seen.iter()
            .filter(|e| matches!(e, Event::Update { .. }))
            .count(),
        2
    );
    let set_opt = acp_unknowns::record(UnknownKind::UnknownField, 1, &[JsonType::String]);
    let expected: Vec<(Option<&'static str>, Value)> =
        acp_unknowns::unknown_and_method(Some(set_opt), None)
            .into_iter()
            .map(|(method, record)| (method, serde_json::to_value(record).unwrap()))
            .collect();
    assert_eq!(unknown_records(&seen), expected);
    link.close().await;
    let replies: Vec<Value> = received(&dir)
        .into_iter()
        .filter(|frame| frame.get("error").is_some())
        .collect();
    assert_eq!(replies.len(), 2);
    for id in [91, 92] {
        let reply = replies.iter().find(|frame| frame["id"] == id).unwrap();
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(reply["error"]["message"], "method not found");
    }
}

#[tokio::test]
async fn concurrent_permission_asks_answer_by_id_and_enforce_allow_only() {
    let (dir, mut link, mut events) = ready_agent("permissions").await;
    let control = link.control();
    let mut prompt = Box::pin(link.prompt(text_prompt("ask")));
    let asks = collect_asks(&mut prompt, &mut events, 2).await;
    assert_eq!(asks[0].0, json!("ask-1"));
    assert_eq!(option_pairs(&asks[0].1), [("allow-once", "allow_once")]);
    assert_eq!(asks[1].0, json!("ask-2"));
    assert_eq!(
        option_pairs(&asks[1].1),
        [("reject-once", "reject_once"), ("allow-once", "allow_once")]
    );
    let ans2 = control.answer_permission(&asks[1].0, Some("allow-once"));
    start_pending(ans2);
    for (id, choice) in [
        (&asks[1].0, Some("reject-once")),
        (&asks[0].0, Some("reject-once")),
    ] {
        control.answer_permission(id, choice).await.unwrap();
    }
    assert_eq!(prompt.await.unwrap().stop_reason, StopReason::EndTurn);
    assert!(no_permissions(&drain(&mut events)));

    let mut prompt = Box::pin(link.prompt(text_prompt("dup")));
    let second = collect_asks(&mut prompt, &mut events, 2).await;
    assert_eq!(
        [&second[0].0, &second[1].0],
        [&json!("ask-3"), &json!("ask-4")]
    );
    control
        .answer_permission(&second[0].0, Some("allow-once"))
        .await
        .unwrap();
    let ans4 = control.answer_permission(&second[1].0, Some("allow-once"));
    start_pending(ans4);
    control.cancel().await.unwrap();
    assert_eq!(prompt.await.unwrap().stop_reason, StopReason::EndTurn);
    assert!(no_permissions(&drain(&mut events)));
    link.close().await;

    let replies = result_replies(received(&dir));
    assert_eq!(replies.len(), 4);
    for (id, outcome) in [
        ("ask-1", "cancelled"),
        ("ask-2", "selected"),
        ("ask-3", "cancelled"),
        ("ask-4", "selected"),
    ] {
        check_reply(&replies, json!(id), outcome);
    }

    let (tx, rx) = oneshot::channel();
    let dropped = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let frames = rt.block_on(async {
            let (dir, mut link, events) = ready_agent("drop-events").await;
            drop(events);
            let done = link.prompt(text_prompt("drop")).await.unwrap();
            assert_eq!(done.stop_reason, StopReason::EndTurn);
            link.close().await;
            received(&dir)
        });
        let _ = tx.send(frames);
    });
    let frames = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    dropped.join().unwrap();
    let replies = result_replies(frames);
    assert_eq!(replies.len(), 1);
    check_reply(&replies, json!("ask-drop"), "cancelled");

    let (dir, mut link, mut events) = ready_agent("close-after-answer").await;
    let pid = read_pid(&dir).unwrap();
    let control = link.control();
    let mut prompt = Box::pin(link.prompt(text_prompt("close")));
    let asks = collect_asks(&mut prompt, &mut events, 2).await;
    assert_eq!(
        [&asks[0].0, &asks[1].0],
        [&json!("ask-close-1"), &json!("ask-close-2")]
    );
    let ans = control.answer_permission(&asks[0].0, Some("allow-once"));
    start_pending(ans);
    control.close().await;
    assert!(matches!(prompt.await, Err(AcpError::Stopped(_))));
    assert!(!alive(pid));
    let replies = result_replies(received(&dir));
    assert_eq!(replies.len(), 2);
    assert_eq!(
        [&replies[0]["id"], &replies[1]["id"]],
        [&json!("ask-close-1"), &json!("ask-close-2")]
    );
    check_reply(&replies, json!("ask-close-1"), "selected");
    check_reply(&replies, json!("ask-close-2"), "cancelled");
}

#[tokio::test]
async fn cancel_answers_open_asks_cancelled_and_gets_cancelled_stop_reason() {
    let (dir, mut link, mut events) = ready_agent("cancel").await;
    let control = link.control();
    let mut prompt = Box::pin(link.prompt(text_prompt("work")));
    assert!(matches!(
        recv_with_prompt(&mut prompt, &mut events).await,
        Some(Event::Permission { ref id, .. }) if id == &json!(5)
    ));
    drop(Box::pin(
        control.answer_permission(&json!(5), Some("allow-once")),
    ));
    control.cancel().await.unwrap();
    assert_eq!(prompt.await.unwrap().stop_reason, StopReason::Cancelled);
    assert!(no_permissions(&drain(&mut events)));
    link.close().await;

    let frames = received(&dir);
    for id in [5, 6] {
        check_reply(&frames, json!(id), "cancelled");
    }
    let cancel = frames
        .iter()
        .find(|f| f["method"] == "session/cancel")
        .unwrap();
    check_outbound(cancel, "session_cancel_notification", |_| {});
}

#[tokio::test]
async fn silent_init_is_bounded_and_stops_process() {
    let (dir, mut launch) = scenario("silent-init");
    launch.start_limit = START_LIMIT;
    let (tx, _events) = mpsc::unbounded_channel();
    let mut start = Box::pin(Link::start(launch, minimal_env, tx));
    wait_init(&dir, START_LIMIT, &mut start).await;
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    tokio::time::pause();
    let err = start.await.err().unwrap();
    assert_eq!(err, AcpError::SlowStart);
    assert_eq!(err.to_string(), SLOW_START);
    assert!(!alive(pid));
}

#[tokio::test]
async fn silent_open_is_bounded_and_stops_process() {
    let (dir, mut launch) = scenario("silent-open");
    launch.start_limit = START_LIMIT;
    let (tx, _events) = mpsc::unbounded_channel();
    let link = Link::start(launch, minimal_env, tx).await.unwrap();
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    let mut open = Box::pin(link.open(None));
    wait_method(&dir, "session/new", START_LIMIT, &mut open).await;
    tokio::time::pause();
    assert_eq!(open.await.unwrap_err(), AcpError::SlowStart);
    assert!(!alive(pid));
}

#[tokio::test]
async fn slow_init_and_open_share_one_start_deadline() {
    let (dir, mut launch) = scenario("silent-open");
    launch.start_limit = START_LIMIT;
    let before = tokio::time::Instant::now();
    let (tx, _events) = mpsc::unbounded_channel();
    let link = Link::start(launch, minimal_env, tx).await.unwrap();
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20)).await;
    let opened_at = tokio::time::Instant::now();
    assert_eq!(link.open(None).await.unwrap_err(), AcpError::SlowStart);
    let ended_at = tokio::time::Instant::now();
    assert!(ended_at >= before + START_LIMIT);
    assert!(ended_at < opened_at + START_LIMIT);
    assert!(!alive(pid));
}

#[tokio::test]
async fn silence_and_blocked_teardown_are_bounded_and_stop_process() {
    let drop_start = async {
        let (dir, mut launch) = scenario("silent-init");
        launch.start_limit = START_LIMIT;
        let (tx, _events) = mpsc::unbounded_channel();
        let mut start = Box::pin(Link::start(launch, minimal_env, tx));
        wait_init(&dir, START_LIMIT, &mut start).await;
        let pid = read_pid(&dir).unwrap();
        assert!(alive(pid));
        drop(start);
        wait_until(START_LIMIT, || (!alive(pid)).then_some(())).await;
    };
    let blocked = |graceful: bool| async move {
        let (dir, mut launch) = scenario("stall-stdin");
        launch.close_limit = Duration::from_millis(250);
        let (tx, _events) = mpsc::unbounded_channel();
        let mut link = Link::start(launch, minimal_env, tx).await.unwrap();
        link.open(None).await.unwrap();
        let pid = read_pid(&dir).unwrap();
        assert!(alive(pid));
        let control = link.control();
        let prompt = link.prompt(vec![PromptBlock::Text {
            text: "x".repeat(2 * 1024 * 1024),
        }]);
        tokio::pin!(prompt);
        let timed = tokio::time::timeout(Duration::from_millis(50), &mut prompt).await;
        assert!(timed.is_err());
        let started = Instant::now();
        if graceful {
            control.close().await;
        } else {
            control.stop().await;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "graceful={graceful}"
        );
        assert!(!alive(pid), "graceful={graceful}");
        assert!(matches!(prompt.await, Err(AcpError::Stopped(_))));
    };
    tokio::join!(drop_start, blocked(false), blocked(true));
}

#[tokio::test]
async fn auth_required_maps_to_its_line_and_never_sends_authenticate() {
    let (dir, link, _events) = start_agent("auth").await;
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    let err = link.open(None).await.unwrap_err();
    assert_eq!(err, AcpError::AuthRequired);
    assert_eq!(err.to_string(), AUTH_REQUIRED);
    assert!(!err.to_string().contains("CANARY"));
    link.close().await;
    assert!(!alive(pid));
    assert!(!received(&dir).iter().any(|f| f["method"] == "authenticate"));
}

#[tokio::test]
async fn unexpected_exit_and_malformed_frame_end_with_errors_and_no_process() {
    let bad = "Antigravity sent a reply Wisp couldn't read.";
    for (name, expected, text) in [
        (
            "crash",
            AcpError::Stopped(Some(ExitStatus::Code { code: 7 })),
            "Antigravity stopped (exit code 7). Your next message starts it again.",
        ),
        (
            "end-broken-stdin",
            AcpError::Stopped(Some(ExitStatus::Code { code: 9 })),
            "Antigravity stopped (exit code 9). Your next message starts it again.",
        ),
        ("malformed", AcpError::MalformedFrame, bad),
        ("malformed-body", AcpError::MalformedFrame, bad),
        ("malformed-id", AcpError::MalformedFrame, bad),
        ("malformed-utf8", AcpError::MalformedFrame, bad),
        ("unsolicited-id", AcpError::MalformedFrame, bad),
    ] {
        let (dir, mut link, mut events) = ready_agent(name).await;
        let pid = read_pid(&dir).unwrap();
        assert!(alive(pid), "{name}");
        let err = link.prompt(text_prompt("go")).await.unwrap_err();
        assert_eq!(err, expected, "{name}");
        assert_eq!(err.to_string(), text, "{name}");
        assert!(!alive(pid), "{name}");
        let tail = drain(&mut events);
        assert!(
            matches!(tail.last(), Some(Event::Ended(ended)) if ended == &expected),
            "{name}"
        );
        if name == "malformed-body" {
            assert_eq!(
                unknown_records(&tail),
                [unk("unknown_field", false, 1, &["number"], false)]
            );
        } else if name == "end-broken-stdin" {
            assert!(!no_permissions(&tail));
            assert_eq!(
                unknown_records(&tail),
                [unk("unknown_field", false, 1, &["bool"], false)]
            );
        }
    }
}

#[tokio::test]
async fn reopen_flags_load_replays_skips_resume_replays_and_falls_back() {
    let (dir, mut link, mut events) = start_agent("load").await;
    drain(&mut events);
    let pid = read_pid(&dir).unwrap();
    assert!(alive(pid));
    let opened = link.open(Some("sess_789xyz")).await.unwrap();
    assert_eq!(
        (opened.source, opened.session_id.as_str()),
        (OpenSource::Loaded, "sess_789xyz")
    );
    let replayed = drain(&mut events);
    assert!(matches!(
        &replayed[0],
        Event::Update {
            update: SessionUpdate::UserMessageChunk { .. },
            replay: true,
            in_prompt: false,
        }
    ));
    assert!(no_permissions(&replayed));
    assert_eq!(
        unknown_records(&replayed),
        [
            unk("unknown_field", false, 1, &["string"], true),
            unk("unknown_update", false, 4, &["string", "array"], true),
            unk("unknown_field", true, 1, &["string"], true),
        ]
    );
    assert_eq!(
        link.prompt(text_prompt("live")).await.unwrap().stop_reason,
        StopReason::EndTurn
    );
    assert!(matches!(
        events.try_recv().unwrap(),
        Event::Update {
            replay: false,
            in_prompt: true,
            ..
        }
    ));
    link.close().await;
    assert!(!alive(pid));
    let frames = received(&dir);
    check_outbound(&frames[1], "session_load_request", |spec| {
        spec["id"] = json!(2);
        spec["params"]["cwd"] = json!(dir.path());
        spec["params"]["mcpServers"] = json!([]);
    });
    check_reply(&frames, json!("replay-ask"), "cancelled");

    let (resume_dir, link, mut events) = start_agent("resume").await;
    assert!(!link.supports_images());
    assert_eq!(
        link.open(Some("sess_789xyz")).await.unwrap().source,
        OpenSource::Resumed
    );
    assert!(events.try_recv().is_err());
    link.close().await;
    assert_eq!(
        received(&resume_dir)[1],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/resume",
            "params": {
                "sessionId": "sess_789xyz",
                "cwd": resume_dir.path(),
                "mcpServers": [],
            },
        })
    );

    for (name, drain_init, expected) in [
        (
            "load-missing",
            true,
            vec![unk("unknown_field", false, 1, &["number"], false)],
        ),
        (
            "resume-missing",
            false,
            vec![
                unk("unknown_field", false, 1, &["bool"], false),
                unk("unknown_field", false, 1, &["number"], false),
            ],
        ),
        ("neither", true, Vec::new()),
    ] {
        let (_dir, link, mut events) = start_agent(name).await;
        if drain_init {
            drain(&mut events);
        }
        let opened = link.open(Some("sess-gone")).await.unwrap();
        assert_eq!(opened.source, OpenSource::FreshAfterReopenFailed, "{name}");
        assert_eq!(opened.session_id, "sess_abc123def456", "{name}");
        assert_eq!(unknown_records(&drain(&mut events)), expected, "{name}");
        link.close().await;
    }
}

#[test]
fn unknown_record_keeps_only_wisp_tags_counts_and_types_never_canaries() {
    let synthetic = json!({
        "sessionUpdate": "CANARY_kind_name",
        "method": "CANARY/method_name",
        "headers": ["Bearer CANARY-header-token"],
        "https://signed.example/CANARY-key?sig=1": "https://signed.example/CANARY-val?sig=2",
        "flag": true,
    });
    let direct = unknown_record(UnknownKind::UnknownUpdate, false, false, &synthetic);
    assert_eq!(
        serde_json::to_value(direct).unwrap(),
        rec(
            "unknown_update",
            false,
            5,
            &["bool", "string", "array"],
            false,
        )
    );
}

#[test]
fn acp_v1_contract_fixtures_match_wire_types_and_extra_fields() {
    check_fixture::<wire::InitializeResponse>(
        "initialize_response",
        "result",
        &[
            "/agentCapabilities/mcpCapabilities",
            "/agentCapabilities/promptCapabilities/audio",
            "/agentCapabilities/promptCapabilities/embeddedContext",
            "/agentInfo",
            "/authMethods",
        ],
        &[(
            "/agentCapabilities/sessionCapabilities",
            json!({"resume": null}),
        )],
    );
    check_fixture::<wire::InitializeResponse>(
        "initialize_response_resume",
        "result",
        &[],
        &[
            ("/agentCapabilities/loadSession", json!(false)),
            (
                "/agentCapabilities/promptCapabilities",
                json!({"image": false}),
            ),
        ],
    );
    for name in [
        "session_new_response",
        "session_new_response_config_options",
        "session_load_response",
        "session_resume_response",
    ] {
        check_fixture::<wire::SessionResponse>(name, "result", &[], &[]);
    }
    check_fixture::<wire::PromptResponse>("session_prompt_response", "result", &[], &[]);
    check_fixture::<wire::PermissionRequest>(
        "session_request_permission_request",
        "params",
        &[],
        &[],
    );

    for (name, extra_paths) in [
        ("update_agent_message_chunk", &["/update/messageId"][..]),
        ("update_tool_call", &["/update/name"][..]),
        ("update_tool_call_update", &[]),
        ("update_plan", &[]),
        ("update_usage_update", &[]),
        ("update_session_info_update", &["/update/_meta"][..]),
        ("update_user_message_chunk", &["/update/messageId"][..]),
        (
            "update_available_commands_update",
            &[
                "/update/availableCommands/0/description",
                "/update/availableCommands/0/input",
                "/update/availableCommands/1/description",
                "/update/availableCommands/2/description",
                "/update/availableCommands/2/input",
            ][..],
        ),
    ] {
        check_fixture::<wire::SessionNotification>(name, "params", extra_paths, &[]);
    }
    let config = check_fixture::<wire::SessionNotification>(
        "update_config_option_update",
        "params",
        &[],
        &[],
    );
    assert!(matches!(
        config.update,
        SessionUpdate::ConfigOptionUpdate { config_options }
            if config_options[1].id == "model" && config_options[1].current_value == "model-2"
    ));
    let info = update_of(&fixture("update_session_info_update")["params"], false);
    assert!(matches!(
        &info[0],
        Event::Update {
            update: SessionUpdate::SessionInfoUpdate { .. },
            replay: false,
            in_prompt: false,
        }
    ));
    assert_eq!(
        unknown_records(&info),
        [unk("unknown_field", false, 2, &["string", "array"], false)]
    );
    assert_eq!(
        serde_json::to_value(PromptBlock::Image {
            data: "AQID".into(),
            mime_type: "image/png".into(),
        })
        .unwrap(),
        json!({"type": "image", "data": "AQID", "mimeType": "image/png"})
    );
}
