use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use wisp_core::acp::{env_allow_list, process_env};

macro_rules! fixture {
    ($stem:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!("../fixtures/acp-v1/", $stem, ".json")))
    };
}

fn with_id(mut frame: Value, id: &Value) -> Value {
    frame["id"] = id.clone();
    frame
}

fn send(out: &mut impl Write, frame: &Value) -> io::Result<()> {
    writeln!(out, "{frame}")?;
    out.flush()
}

fn result(id: &Value, body: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": body})
}

fn err(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn update(sid: &str, body: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": sid, "update": body},
    })
}

fn canary_update(sid: &str, kind: &str, tag: &str) -> Value {
    let key = format!("https://signed.example/CANARY-{tag}-key");
    let val = format!("https://signed.example/CANARY-{tag}-val");
    update(
        sid,
        json!({
            "sessionUpdate": kind,
            "inventedFixture": "not-observed-from-agy",
            "headers": [format!("Bearer CANARY-{tag}-header")],
            key: val,
        }),
    )
}

fn thought(sid: &str, text: &str) -> Value {
    update(
        sid,
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}),
    )
}

fn ask(id: Value, allow_only: bool, reverse: bool) -> Result<Value, serde_json::Error> {
    let mut frame = with_id(fixture!("session_request_permission_request")?, &id);
    if let Some(opts) = frame["params"]["options"].as_array_mut() {
        if allow_only {
            opts.truncate(1);
        } else if reverse {
            opts.reverse();
        }
    }
    Ok(frame)
}

fn init_response(scenario: &str, id: &Value) -> Result<Value, serde_json::Error> {
    let mut frame = match scenario {
        "resume" | "resume-missing" => fixture!("initialize_response_resume")?,
        _ => fixture!("initialize_response")?,
    };
    match scenario {
        "version-2" => frame["result"]["protocolVersion"] = json!(2),
        "auth" => frame["result"]["authMethods"] = json!([{"id": "google", "name": "Google"}]),
        "neither" => frame["result"]["agentCapabilities"]["loadSession"] = json!(false),
        "resume-missing" => {
            frame["result"]["agentCapabilities"]["sessionCapabilities"]["resume"]["vendorFlag"] =
                json!(true);
        }
        _ => {}
    }
    Ok(with_id(frame, id))
}

fn maybe_finish(
    out: &mut impl Write,
    scenario: &str,
    pending: &mut Option<Value>,
    waiting: &[Value],
    saw_cancel: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if waiting.is_empty()
        && scenario != "close-after-answer"
        && (scenario != "cancel" || saw_cancel)
        && let Some(pid) = pending.take()
    {
        let mut done = with_id(fixture!("session_prompt_response")?, &pid);
        if scenario == "cancel" {
            done["result"]["stopReason"] = json!("cancelled");
        } else if scenario == "unknown-and-method" {
            done["envelopeExtra"] = json!(7);
            done["result"]["promptExtra"] = json!(true);
        }
        send(out, &done)?;
    }
    Ok(())
}

fn prompt_frames(scenario: &str, sid: &str, prompts: u32) -> Result<Vec<Value>, serde_json::Error> {
    Ok(match (scenario, prompts) {
        ("cancel", _) => vec![fixture!("session_request_permission_request")?],
        ("drop-events", _) => vec![ask(json!("ask-drop"), true, false)?],
        ("close-after-answer", _) => vec![
            ask(json!("ask-close-1"), false, false)?,
            ask(json!("ask-close-2"), false, false)?,
        ],
        ("permissions", 1) => vec![
            ask(json!("ask-1"), true, false)?,
            ask(json!("ask-2"), false, true)?,
        ],
        ("permissions", _) => vec![
            ask(json!("ask-3"), true, false)?,
            ask(json!("ask-3"), true, false)?,
            ask(json!("ask-4"), true, false)?,
        ],
        ("load", _) => vec![thought(sid, "live")],
        ("unknown-and-method", _) => vec![
            canary_update(sid, "CANARY_unknown_kind", "kind"),
            update(
                sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "_meta": null,
                    "content": {
                        "type": "text",
                        "text": "ok",
                        "nestedCanary": {
                            "https://signed.example/CANARY-nested-key": [
                                "Bearer CANARY-nested-val",
                            ],
                        },
                    },
                }),
            ),
            update(
                sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "CANARY-sibling",
                    "content": {
                        "type": "image",
                        "mimeType": "image/png",
                        "data": "CANARY-invented-image-bytes",
                    },
                }),
            ),
            update(
                sid,
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "audio", "data": "CANARY-invented-audio-bytes"},
                }),
            ),
            update(
                sid,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-diff",
                    "title": "Edit a.rs",
                    "status": "completed",
                    "content": [{
                        "type": "diff",
                        "path": "a.rs",
                        "oldText": "CANARY-invented-diff-old",
                        "newText": "CANARY-invented-diff-new",
                    }],
                    "_meta": {
                        "https://signed.example/CANARY-ext-key": ["Bearer CANARY-ext-header"],
                    },
                }),
            ),
            json!({
                "jsonrpc": "2.0",
                "id": 91,
                "method": "fs/read_text_file",
                "params": {"path": "/invented/CANARY-fs-path"},
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 92,
                "method": "CANARY/secret_method",
                "params": {
                    "headers": ["Bearer CANARY-method-header"],
                    "https://signed.example/CANARY-method-key": 42,
                },
            }),
        ],
        _ => vec![
            thought(sid, "thinking"),
            fixture!("update_agent_message_chunk")?,
            fixture!("update_tool_call")?,
            fixture!("update_tool_call_update")?,
            fixture!("update_plan")?,
            fixture!("update_usage_update")?,
            fixture!("update_session_info_update")?,
            fixture!("update_config_option_update")?,
        ],
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().skip(1).collect::<Vec<_>>() != ["acp"] {
        std::process::exit(2);
    }
    if let Ok(raw_id) = fs::read_to_string("acp-emit-end") {
        let id: Value = serde_json::from_str(raw_id.trim())?;
        let _ = io::stdin().read_to_end(&mut Vec::new());
        std::thread::sleep(Duration::from_millis(10));
        let mut out = io::stdout().lock();
        send(&mut out, &ask(json!("ask-end"), true, false)?)?;
        let mut done = with_id(fixture!("session_prompt_response")?, &id);
        done["result"]["promptExtra"] = json!(true);
        send(&mut out, &done)?;
        std::thread::sleep(Duration::from_secs(5));
        return Ok(());
    }
    fs::write("acp-agent.pid", format!("{}\n", std::process::id()))?;
    let allow: Vec<&str> = env_allow_list().collect();
    let extra = std::env::vars_os()
        .filter(|(k, _)| !k.to_str().is_some_and(|n| allow.contains(&n)))
        .count();
    fs::write("acp-env-extra", format!("{extra}"))?;
    let scenario = fs::read_to_string("acp-scenario")
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "hello".into());
    if scenario == "env-markers"
        && (extra > 0
            || allow
                .iter()
                .any(|&n| process_env(n) != Some(OsString::from(format!("marker-{n}")))))
    {
        std::process::exit(3);
    }
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open("acp-received.jsonl")?;
    let mut out = io::stdout().lock();
    let mut sid = String::from("sess-0");
    let mut pending: Option<Value> = None;
    let mut waiting: Vec<Value> = Vec::new();
    let (mut saw_cancel, mut repeated_ask, mut prompts) = (false, false, 0u32);

    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        writeln!(log, "{line}")?;
        let msg: Value = serde_json::from_str(&line)?;
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method.is_empty() || method == "session/cancel" {
            if method == "session/cancel" {
                saw_cancel = true;
                if scenario == "cancel" {
                    send(&mut out, &ask(json!(6), false, false)?)?;
                    waiting.push(json!(6));
                }
            } else if let Some(id) = msg.get("id")
                && let Some(pos) = waiting.iter().position(|w| w == id)
            {
                waiting.remove(pos);
                if scenario == "permissions" && !repeated_ask && id == &json!("ask-2") {
                    repeated_ask = true;
                    send(&mut out, &ask(json!("ask-2"), false, true)?)?;
                }
            }
            maybe_finish(&mut out, &scenario, &mut pending, &waiting, saw_cancel)?;
            continue;
        }
        let Some(id) = msg.get("id") else {
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" if scenario == "silent-init" => {}
            "initialize" => {
                if scenario == "slow-init-open" {
                    while !Path::new("acp-go").exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                send(&mut out, &init_response(&scenario, id)?)?;
            }
            "session/new" | "session/load" | "session/resume" if scenario == "silent-open" => {}
            "session/new" | "session/load" | "session/resume" if scenario == "auth" => {
                send(
                    &mut out,
                    &err(id, -32000, "CANARY-auth-text-must-never-show"),
                )?;
            }
            "session/load" | "session/resume"
                if matches!(scenario.as_str(), "load-missing" | "resume-missing") =>
            {
                let mut reply = err(id, -32002, "CANARY-missing-session");
                reply["error"]["data"] = json!({"secret": "CANARY-err-data"});
                reply["error"]["retryAfter"] = json!(5);
                send(&mut out, &reply)?;
            }
            "session/load" | "session/resume" => {
                sid = params["sessionId"]
                    .as_str()
                    .unwrap_or("sess-reopened")
                    .to_owned();
                if method == "session/load" {
                    send(&mut out, &fixture!("update_user_message_chunk")?)?;
                    send(
                        &mut out,
                        &canary_update(&sid, "CANARY_replay_kind", "replay"),
                    )?;
                    let mut replayed = ask(json!("replay-ask"), false, false)?;
                    replayed["params"]["_meta"] = json!({"k": "v"});
                    send(&mut out, &replayed)?;
                }
                send(&mut out, &result(id, json!({})))?;
            }
            "session/new" => {
                if scenario == "slow-init-open" {
                    std::thread::sleep(Duration::from_millis(1800));
                }
                let mut reply = match scenario.as_str() {
                    "load-missing" | "resume-missing" | "neither" => {
                        fixture!("session_new_response")?
                    }
                    _ => fixture!("session_new_response_config_options")?,
                };
                if scenario == "unknown-and-method" {
                    reply["result"]["openExtra"] = json!(1);
                }
                if let Some(new_id) = reply["result"]["sessionId"].as_str() {
                    sid = new_id.to_owned();
                }
                send(&mut out, &with_id(reply, id))?;
                if scenario == "stall-stdin" {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            "session/set_config_option" => {
                let body = if scenario == "unknown-and-method" {
                    json!({"configOptions": [], "optExtra": "x"})
                } else {
                    json!({"configOptions": []})
                };
                send(&mut out, &result(id, body))?;
            }
            "session/prompt" if scenario == "crash" => std::process::exit(7),
            "session/prompt" if scenario == "malformed" => {
                writeln!(out, "{{not-valid-json-CANARY")?;
                out.flush()?;
            }
            "session/prompt" if scenario == "malformed-body" => {
                let mut reply = result(id, json!({}));
                reply["envelopeExtra"] = json!(9);
                send(&mut out, &reply)?;
            }
            "session/prompt" if scenario == "malformed-id" => {
                send(
                    &mut out,
                    &result(&json!({"bad": 1}), json!({"stopReason": "end_turn"})),
                )?;
            }
            "session/prompt" if scenario == "end-broken-stdin" => {
                fs::write("acp-emit-end", id.to_string())?;
                #[allow(
                    clippy::zombie_processes,
                    reason = "parent exits; Wisp kills the process group"
                )]
                let _child = Command::new(std::env::current_exe()?)
                    .arg("acp")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::null())
                    .spawn()?;
                std::process::exit(9);
            }
            "session/prompt" if scenario == "malformed-utf8" => {
                out.write_all(b"\xff\xfe\n")?;
                out.flush()?;
            }
            "session/prompt" => {
                prompts += 1;
                for frame in prompt_frames(&scenario, &sid, prompts)? {
                    if frame.get("method").is_some()
                        && let Some(req_id) = frame.get("id").filter(|v| !v.is_null())
                        && !waiting.contains(req_id)
                    {
                        waiting.push(req_id.clone());
                    }
                    send(&mut out, &frame)?;
                }
                pending = Some(id.clone());
                maybe_finish(&mut out, &scenario, &mut pending, &waiting, saw_cancel)?;
            }
            _ => send(&mut out, &err(id, -32601, "method not found"))?,
        }
    }
    Ok(())
}
