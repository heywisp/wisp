use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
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

fn chunk(sid: &str, thought: bool, text: &str) -> Value {
    let kind = if thought {
        "agent_thought_chunk"
    } else {
        "agent_message_chunk"
    };
    update(
        sid,
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
    )
}

fn prompt_done(id: &Value, stop: Option<&str>) -> Result<Value, serde_json::Error> {
    let mut done = with_id(fixture!("session_prompt_response")?, id);
    if let Some(reason) = stop {
        done["result"]["stopReason"] = json!(reason);
    }
    Ok(done)
}

fn counted(
    id: &Value,
    stop: Option<&str>,
    [input, read, output, thought]: [u64; 4],
) -> Result<Value, serde_json::Error> {
    let mut done = prompt_done(id, stop)?;
    done["result"]["usage"] = json!({
        "inputTokens": input,
        "outputTokens": output,
        "cachedReadTokens": read,
        "cachedWriteTokens": 0,
        "thoughtTokens": thought,
        "totalTokens": input + read + output
    });
    Ok(done)
}

fn command_list(scenario: &str) -> Result<Option<Value>, serde_json::Error> {
    if scenario != "no-compact" && !scenario.starts_with("compact") {
        return Ok(None);
    }
    let mut list = fixture!("update_available_commands_update")?;
    if scenario != "no-compact"
        && let Value::Array(names) = &mut list["params"]["update"]["availableCommands"]
    {
        names.push(json!({"name": "compact"}));
    }
    Ok(Some(list))
}

struct Mcp {
    _process: Child,
    input: ChildStdin,
    output: io::BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(entry: &Value) -> Option<Self> {
        let args = entry["args"].as_array()?.iter().filter_map(Value::as_str);
        let mut process = Command::new(entry["command"].as_str()?)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let input = process.stdin.take()?;
        let output = io::BufReader::new(process.stdout.take()?);
        Some(Self {
            _process: process,
            input,
            output,
            next: 0,
        })
    }

    fn request(&mut self, method: &str, mut params: Value) -> Option<u64> {
        self.next += 1;
        let info = json!({"name": "antigravity-client", "version": "v1.0.0"});
        params["_meta"] = json!({
            "io.modelcontextprotocol/clientCapabilities": {"roots": {"listChanged": true}},
            "io.modelcontextprotocol/clientInfo": info,
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        });
        let frame = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        send(&mut self.input, &frame).ok()?;
        Some(self.next)
    }

    fn ask(&mut self, method: &str, params: Value) -> Option<Value> {
        let id = self.request(method, params)?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.output.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let answer: Value = serde_json::from_str(&line).ok()?;
            if answer["id"] == id {
                return Some(answer);
            }
        }
    }

    fn cancel(&mut self, id: u64) {
        let params = json!({"requestId": id});
        let method = "notifications/cancelled";
        let frame = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = send(&mut self.input, &frame);
    }
}

fn relay(params: &Value) -> Option<Mcp> {
    let mut mcp = Mcp::start(params["mcpServers"].get(0)?)?;
    mcp.ask("server/discover", json!({}))?;
    Some(mcp)
}

fn wait_file(name: &str) {
    while !std::path::Path::new(name).exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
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

fn ask_titled(id: Value, title: &str) -> Result<Value, serde_json::Error> {
    let mut frame = ask(id, false, false)?;
    frame["params"]["toolCall"]["title"] = json!(title);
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
        "no-images" => {
            frame["result"]["agentCapabilities"]["promptCapabilities"]["image"] = json!(false);
        }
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
    sid: &str,
    pending: &mut Option<Value>,
    waiting: &[Value],
    saw_cancel: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if waiting.is_empty()
        && !matches!(
            scenario,
            "close-after-answer" | "cancel-grace" | "cancel-race-end"
        )
        && (!matches!(scenario, "cancel" | "perm-cancelling") || saw_cancel)
        && let Some(pid) = pending.take()
    {
        if scenario.starts_with("perm-") && !saw_cancel {
            send(out, &chunk(sid, false, "perm done"))?;
        }
        let cancelled = matches!(scenario, "cancel" | "perm-cancelling");
        let mut done = prompt_done(&pid, cancelled.then_some("cancelled"))?;
        if scenario == "unknown-and-method" {
            done["envelopeExtra"] = json!(7);
            done["result"]["promptExtra"] = json!(true);
        }
        send(out, &done)?;
    }
    Ok(())
}

fn wisp_perm_frames() -> Result<Vec<Value>, serde_json::Error> {
    let allow = json!({"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"});
    let reject_once = json!({"optionId": "reject-once", "name": "Reject", "kind": "reject_once"});
    let reject_always =
        json!({"optionId": "reject-always", "name": "Always reject", "kind": "reject_always"});
    let raw = fs::read_to_string("acp-wisp-paths").unwrap_or_default();
    let mut frames = Vec::new();
    for (i, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let Some((offer, path)) = line.split_once('\t') else {
            continue;
        };
        let mut frame = ask(json!(format!("wisp-{}", i + 1)), false, false)?;
        frame["params"]["toolCall"]["kind"] = json!("read");
        frame["params"]["toolCall"]["locations"] = json!([{"path": path}]);
        frame["params"]["options"] = match offer {
            "all" => json!([&allow, &reject_once, &reject_always]),
            "always" => json!([&allow, &reject_always]),
            _ => json!([&allow]),
        };
        frames.push(frame);
    }
    Ok(frames)
}

const HELD_STEP: &str = "CANARY-acp-held-0123456789abcdef";

fn said(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

fn changed(path: String, old: &str, new: &str) -> Value {
    json!({"type": "diff", "path": path, "oldText": old, "newText": new})
}

fn agy_step(sid: &str, step: &Value, frame: Value) -> Value {
    let mut body = step.clone();
    if let (Some(fields), Value::Object(extra)) = (body.as_object_mut(), frame) {
        fields.extend(extra);
    }
    update(sid, body)
}

fn card_frames(sid: &str) -> Vec<Value> {
    let here = std::env::current_dir().unwrap_or_default();
    let at = |name: &str| here.join(name).display().to_string();
    let step = |id: &str, kind: &str, title: &str, input: Value| {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "title": title,
            "kind": kind,
            "rawInput": input,
        })
    };
    let file = |id: &str, kind: &str, title: &str, name: &str| {
        let mut base = step(id, kind, title, json!({"Path": at(name)}));
        base["locations"] = json!([{"path": at(name)}]);
        base
    };
    let run = |id: &str, title: &str, command: &str| {
        step(id, "execute", title, json!({"CommandLine": command}))
    };
    let begun = json!({"sessionUpdate": "tool_call", "status": "in_progress"});
    let done = |text: &str| json!({"status": "completed", "content": [said(text)]});
    let edit_a = file("call-a", "edit", "Edit the config", "src/a.rs");
    let key_title = "Run sk-ant-CANARY0123456789abcdefghijklmn";
    let run_b = run("call-b", key_title, "cargo clippy --workspace");
    let error = format!("error: one\nerror: {HELD_STEP}");
    let head_101 = "Command exited with code 101.\n\nCommand output:\n";
    let wrapped = format!("{head_101}{head_101}{error}");
    let failed = json!({
        "status": "completed",
        "content": [said(&wrapped)],
        "rawOutput": {"output": error, "exit_code": 101},
    });
    let edit_e = file("call-e", "edit", "Edit the notes", "src/b.rs");
    let diff = json!({
        "status": "completed",
        "content": [changed(at("src/a.rs"), &format!("x = {HELD_STEP}\n"), "x = 2\n")],
    });
    let zero_head = "Command exited with code 0.\n\nCommand output:\n";
    let run_f = run("call-f", "printf ok", "printf ok");
    let unbadged = done(&format!("{zero_head}ok"));
    let read_g = file("call-g", "read", "Read the log", "build.log");
    let mut read_done = done(&format!("{zero_head}line 1"));
    read_done["rawOutput"] = json!({"exit_code": 0});
    let relay = json!({"Arguments": {"text": "hi"}, "ServerName": "wisp", "ToolName": "echo"});
    let relay_h = step("call-h", "execute", "Echo hi", relay);
    let mut relayed = done("CANARY-relay-text");
    relayed["rawOutput"] = json!({"exit_code": 0});
    let edit_i = file("call-i", "edit", "Edit two files", "src/c.rs");
    let edits = json!({"status": "completed", "content": [
        changed(at("sk-ant-CANARY0123456789abcdefghijklmn.rs"), "a\n", "b\n"),
        changed(at("src/c.rs"), "c\n", "d\n"),
        changed(at("src/d.rs"), "same\n", "same\n"),
        changed(at("big.log"), "", &"\n".repeat(10_001)),
    ]});
    let delete_j = file("call-j", "delete", "Delete old.rs", "old.rs");
    let deleted = json!({"status": "completed", "content": [changed(at("old.rs"), "x\ny\n", "")]});
    let mut move_k = file("call-k", "move", "Move m.rs", "src/m.rs");
    move_k["locations"] = json!([{"path": at("src/m.rs")}, {"path": at("lib/m.rs")}]);
    let run_l = run("call-l", "printf note", "printf note");
    let later = json!({
        "status": "completed",
        "content": [said("first\nCommand exited with code 0.\n\nCommand output:\ninner")],
        "rawOutput": {"exit_code": 0},
    });
    vec![
        chunk(sid, false, "before"),
        agy_step(sid, &edit_a, begun.clone()),
        agy_step(sid, &run_b, begun.clone()),
        agy_step(sid, &run_b, failed),
        agy_step(sid, &edit_e, begun.clone()),
        agy_step(sid, &edit_a, diff.clone()),
        agy_step(sid, &edit_a, diff),
        agy_step(sid, &run_f, begun.clone()),
        agy_step(sid, &run_f, unbadged),
        agy_step(sid, &read_g, begun.clone()),
        agy_step(sid, &read_g, read_done),
        agy_step(sid, &relay_h, begun),
        agy_step(sid, &relay_h, relayed),
        update(
            sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-d",
                "title": "Fetch spec",
                "kind": "fetch",
                "status": "completed",
                "content": [said("page")],
            }),
        ),
        agy_step(sid, &edit_i, edits),
        agy_step(sid, &delete_j, deleted),
        agy_step(sid, &move_k, json!({"status": "completed"})),
        agy_step(sid, &run_l, later),
        update(
            sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-m",
                "title": "Read ../../../../home/CANARY/secret.txt",
                "kind": "read",
                "status": "completed",
            }),
        ),
        update(
            sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-c",
                "title": "Search the docs",
                "kind": "search",
                "status": "in_progress",
                "content": [said("found")],
            }),
        ),
        update(
            sid,
            json!({
                "sessionUpdate": "plan",
                "entries": [{"content": "Check status", "status": "weird"}],
            }),
        ),
        update(sid, json!({"sessionUpdate": "plan", "entries": []})),
        update(
            sid,
            json!({
                "sessionUpdate": "session_info_update",
                "title": format!(
                    "{}https://user:CANARY_acp_pass_012345678@example.invalid/x",
                    "topic ".repeat(27)
                ),
            }),
        ),
        chunk(sid, false, "after"),
    ]
}

fn prompt_frames(scenario: &str, sid: &str, prompts: u32) -> Result<Vec<Value>, serde_json::Error> {
    Ok(match (scenario, prompts) {
        ("auth-once", _) => vec![chunk(sid, false, "retried ok")],
        ("perm-wisp-files", _) => wisp_perm_frames()?,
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
        ("load", _) => vec![chunk(sid, true, "live")],
        ("no-images", _) => vec![chunk(sid, false, "got note")],
        (
            "set-option-refused" | "set-option-then-update" | "gemini-offer" | "levels-by-model",
            _,
        ) => {
            vec![chunk(sid, false, "ok")]
        }
        ("perm-ask", _) => {
            let mut frame = ask_titled(json!("perm-1"), "Run cargo test")?;
            let opt = json!({
                "optionId": "allow-always", "name": "Always allow", "kind": "allow_always"
            });
            if let Some(opts) = frame["params"]["options"].as_array_mut() {
                opts.insert(0, opt);
            }
            vec![frame]
        }
        ("perm-allow-always", _) => {
            let mut frame = ask_titled(json!("always-1"), "Run build")?;
            frame["params"]["options"] = json!([
                {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"},
                {"optionId": "allow-always", "name": "Always allow", "kind": "allow_always"},
            ]);
            vec![frame]
        }
        ("perm-no-allow", _) => {
            let reject = json!([
                {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"},
                {"optionId": "reject-always", "name": "Always reject", "kind": "reject_always"},
            ]);
            let mut titled = ask_titled(json!("no-allow-1"), "Delete temp")?;
            titled["params"]["toolCall"]["toolCallId"] = json!("call-no-allow-1");
            titled["params"]["options"] = reject.clone();
            let mut plain = ask(json!("no-allow-2"), false, false)?;
            plain["params"]["toolCall"]["toolCallId"] = json!("call-no-allow-2");
            plain["params"]["options"] = reject;
            vec![titled, plain]
        }
        ("perm-busy", _) => vec![
            ask_titled(json!("busy-1"), "First command")?,
            ask_titled(json!("busy-2"), "Second command")?,
        ],
        ("perm-dup", _) => vec![
            ask_titled(json!("dup-1"), "First dup")?,
            ask_titled(json!("dup-1"), "First dup")?,
            ask_titled(json!("dup-2"), "Second ask")?,
        ],
        ("perm-unsafe", _) => {
            let mut all_bad = ask_titled(json!("unsafe-all-opts"), "Safe title")?;
            if let Some(opts) = all_bad["params"]["options"].as_array_mut() {
                opts.truncate(1);
                opts[0]["name"] = json!("Allow sk-ant-CANARY9876543210abcdefghijkl");
            }
            let mut mixed = ask_titled(json!("mixed-opts"), "Mixed options")?;
            if let Some(opts) = mixed["params"]["options"].as_array_mut() {
                opts.reverse();
                opts[0]["name"] = json!("Allow sk-ant-CANARY1111222233334444555566");
            }
            vec![
                ask_titled(
                    json!("unsafe-title"),
                    "Run sk-ant-CANARY0123456789abcdefghijklmn",
                )?,
                ask_titled(
                    json!("unsafe-parent-home"),
                    "Read ../../../../home/CANARY/secret.txt",
                )?,
                all_bad,
                mixed,
            ]
        }
        ("cards", _) => card_frames(sid),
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
                    }, {
                        "type": "image",
                        "mimeType": "image/png",
                        "data": "CANARY-invented-step-image",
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
            chunk(sid, true, "thinking"),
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

fn main() -> ExitCode {
    if let Some(code) = wisp_core::jobs::exec::pty::serve_helper() {
        return code;
    }
    match agent() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}

fn agent() -> Result<(), Box<dyn std::error::Error>> {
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
    let job = std::env::var_os(wisp_protocol::WISP_JOB);
    let allowed = |n: &str| n == wisp_protocol::WISP_JOB || allow.contains(&n);
    let extra = std::env::vars_os()
        .filter(|(k, _)| !k.to_str().is_some_and(allowed))
        .count();
    fs::write("acp-env-extra", format!("{extra}"))?;
    let job_text = job.as_deref().and_then(OsStr::to_str).unwrap_or_default();
    fs::write("acp-env-job", job_text)?;
    let scenario = fs::read_to_string("acp-scenario")
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "hello".into());
    if scenario == "env-markers"
        && (extra > 0
            || job.as_deref() != Some(OsStr::new("1"))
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
    let mut mcp: Option<Mcp> = None;
    let mut pending: Option<Value> = None;
    let mut waiting: Vec<Value> = Vec::new();
    let (mut saw_cancel, mut repeated_ask, mut reopened, mut prompts) = (false, false, false, 0u32);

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
                } else if scenario == "perm-cancelling" {
                    send(&mut out, &ask_titled(json!("stop-1"), "Stop ask")?)?;
                    waiting.push(json!("stop-1"));
                } else if matches!(scenario.as_str(), "cancel-grace" | "cancel-race-end")
                    && let Some(pid) = pending.take()
                {
                    if scenario == "cancel-grace" {
                        send(&mut out, &chunk(&sid, false, " more"))?;
                    }
                    let stop = (scenario == "cancel-grace").then_some("cancelled");
                    send(&mut out, &prompt_done(&pid, stop)?)?;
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
            maybe_finish(
                &mut out,
                &scenario,
                &sid,
                &mut pending,
                &waiting,
                saw_cancel,
            )?;
            continue;
        }
        let Some(id) = msg.get("id") else {
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" if scenario == "silent-init" => {}
            "initialize" if scenario == "init-error" => {
                let mut reply = err(id, -32005, "CANARY-init-err");
                reply["error"]["initExtra"] = json!(9);
                send(&mut out, &reply)?;
            }
            "initialize" if scenario == "gate-init" => {
                wait_file("acp-release");
                send(&mut out, &init_response(&scenario, id)?)?;
            }
            "initialize" => send(&mut out, &init_response(&scenario, id)?)?,
            "session/new" | "session/load" | "session/resume" if scenario == "silent-open" => {}
            "session/new" | "session/load" | "session/resume" if scenario == "auth" => {
                send(
                    &mut out,
                    &err(id, -32000, "CANARY-auth-text-must-never-show"),
                )?;
            }
            "session/new"
                if scenario == "auth-once" && !std::path::Path::new("acp-auth-failed").exists() =>
            {
                fs::write("acp-auth-failed", "1")?;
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
                reopened = true;
                let reply = if method == "session/load" {
                    fixture!("session_load_response")?
                } else {
                    fixture!("session_resume_response")?
                };
                send(&mut out, &with_id(reply, id))?;
                if let Some(list) = command_list(&scenario)? {
                    send(&mut out, &list)?;
                }
                if scenario == "wisp-tools" {
                    mcp = relay(&params);
                }
            }
            "session/new" => {
                let mut reply = match scenario.as_str() {
                    "load-missing" | "resume-missing" | "neither" => {
                        fixture!("session_new_response")?
                    }
                    _ => fixture!("session_new_response_config_options")?,
                };
                if scenario == "unknown-and-method" {
                    reply["result"]["openExtra"] = json!(1);
                }
                if scenario == "gemini-offer" {
                    let model = &mut reply["result"]["configOptions"][1];
                    model["currentValue"] = json!("gemini-4-carbon");
                    model["options"] = json!([
                        {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"},
                        {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                    ]);
                }
                if scenario == "secret-session" {
                    reply["result"]["sessionId"] =
                        json!("sess-CANARY-acp-session-secret-0123456789-tail");
                } else if scenario == "secret-session-late" {
                    reply["result"]["sessionId"] =
                        json!("sess-CANARY-acp-session-late-0123456789-tail");
                }
                if let Ok(custom) = fs::read_to_string("acp-session-id") {
                    let custom = custom.trim();
                    if !custom.is_empty() {
                        reply["result"]["sessionId"] = json!(custom);
                    }
                }
                if let Some(new_id) = reply["result"]["sessionId"].as_str() {
                    sid = new_id.to_owned();
                }
                if scenario == "post-turn-exit" {
                    send(&mut out, &chunk(&sid, false, "stray during open"))?;
                }
                send(&mut out, &with_id(reply, id))?;
                if let Some(list) = command_list(&scenario)? {
                    send(&mut out, &list)?;
                }
                if scenario == "wisp-tools" {
                    mcp = relay(&params);
                    let tools = mcp.as_mut().and_then(|m| m.ask("tools/list", json!({})));
                    let listed = tools.map(|tools| tools["result"]["tools"].to_string());
                    fs::write("acp-tools-listed", listed.unwrap_or_default())?;
                }
                if scenario == "stall-stdin" {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            "session/set_config_option" if scenario == "set-option-refused" => {
                let mut reply = err(id, -32602, "CANARY-model-refused");
                reply["error"]["data"] = json!({"secret": "CANARY-model-data"});
                send(&mut out, &reply)?;
            }
            "session/set_config_option" => {
                let body = if scenario == "unknown-and-method" {
                    json!({"configOptions": [], "optExtra": "x"})
                } else if scenario == "levels-by-model"
                    && params["configId"] == "model"
                    && params["value"] == "model-2"
                {
                    let mut opened = fixture!("session_new_response_config_options")?;
                    let mut options = opened["result"]["configOptions"].take();
                    options[1]["currentValue"] = json!("model-2");
                    options[2]["options"] = json!([
                        {"value": "low", "name": "Low"},
                        {"value": "high", "name": "High"},
                    ]);
                    json!({"configOptions": options})
                } else {
                    json!({"configOptions": []})
                };
                send(&mut out, &result(id, body))?;
                if scenario == "set-option-then-update" {
                    let mut upd = fixture!("update_config_option_update")?;
                    upd["params"]["update"]["configOptions"][1]["currentValue"] = json!("model-1");
                    send(&mut out, &upd)?;
                }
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
            "session/prompt" if scenario == "unsolicited-id" => {
                send(&mut out, &result(&json!(999), json!({})))?;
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
            "session/prompt" if scenario == "prompt-rpc-error" && prompts == 0 => {
                prompts += 1;
                if std::path::Path::new("acp-gate").exists() {
                    send(&mut out, &chunk(&sid, false, "before error"))?;
                    wait_file("acp-release");
                }
                send(&mut out, &err(id, -32005, "CANARY-prompt-rpc-error"))?;
            }
            "session/prompt" if scenario == "text-then-exit" => {
                send(
                    &mut out,
                    &update(
                        &sid,
                        json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": "call-exit",
                            "title": "Run checks",
                            "kind": "execute",
                            "status": "pending",
                        }),
                    ),
                )?;
                send(&mut out, &chunk(&sid, false, "partial before exit"))?;
                eprintln!("CANARY-stderr-must-never-show");
                std::process::exit(7);
            }
            "session/prompt" if scenario == "answer-then-exit" => {
                send(&mut out, &chunk(&sid, false, "done before exit"))?;
                send(&mut out, &prompt_done(id, None)?)?;
                send(&mut out, &chunk(&sid, false, "stray after answer"))?;
                std::process::exit(0);
            }
            "session/prompt" if scenario == "idle-between-turns" => {
                prompts += 1;
                let reply = if prompts == 1 { "ok" } else { "real" };
                send(&mut out, &chunk(&sid, false, reply))?;
                send(&mut out, &prompt_done(id, None)?)?;
                if prompts == 1 {
                    wait_file("acp-idle");
                    send(&mut out, &chunk(&sid, false, "idle leak"))?;
                    send(
                        &mut out,
                        &update(
                            &sid,
                            json!({
                                "sessionUpdate": "session_info_update",
                                "title": "Idle title",
                            }),
                        ),
                    )?;
                }
            }
            "session/prompt" if scenario == "post-turn-exit" => {
                send(&mut out, &chunk(&sid, false, "turn ok"))?;
                send(&mut out, &prompt_done(id, None)?)?;
                if !std::path::Path::new("acp-exited-once").exists() {
                    wait_file("acp-post-turn");
                    fs::write("acp-exited-once", "1")?;
                    send(&mut out, &canary_update(&sid, "CANARY_post_turn", "post"))?;
                    send(&mut out, &chunk(&sid, false, "stray between turns"))?;
                    std::process::exit(0);
                }
            }
            "session/prompt"
                if matches!(
                    scenario.as_str(),
                    "gate-prompt" | "gate-secret-text" | "gate-secret-thought"
                ) =>
            {
                let (thought, text) = match scenario.as_str() {
                    "gate-secret-text" => (false, "hello CANARY-acp-stream-"),
                    "gate-secret-thought" => (true, "hello CANARY-acp-stream-"),
                    _ => (false, "in flight"),
                };
                send(&mut out, &chunk(&sid, thought, text))?;
                if scenario != "gate-prompt" || reopened {
                    wait_file("acp-release");
                    send(&mut out, &prompt_done(id, None)?)?;
                }
            }
            "session/prompt" if scenario == "stall-ask" => {
                let big = json!("p".repeat(2 * 1024 * 1024));
                send(&mut out, &ask(big, true, false)?)?;
                send(&mut out, &chunk(&sid, false, "waiting on ask"))?;
                std::thread::sleep(Duration::from_secs(60));
            }
            "session/prompt"
                if matches!(
                    scenario.as_str(),
                    "cancel-grace" | "cancel-race-end" | "perm-cancelling"
                ) =>
            {
                prompts += 1;
                if prompts == 1 {
                    send(&mut out, &chunk(&sid, false, "partial"))?;
                    pending = Some(id.clone());
                } else {
                    send(&mut out, &chunk(&sid, false, "after cancel"))?;
                    send(&mut out, &prompt_done(id, None)?)?;
                }
            }
            "session/prompt" if scenario == "perm-late" => {
                send(&mut out, &chunk(&sid, false, "done"))?;
                send(&mut out, &prompt_done(id, None)?)?;
                send(&mut out, &ask_titled(json!("late-1"), "Late ask")?)?;
            }
            "session/prompt" if scenario == "wisp-tools" => {
                prompts += 1;
                let calls = fs::read_to_string("acp-tool-calls.jsonl").unwrap_or_default();
                let mut results = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("acp-tool-results.jsonl")?;
                let mut sent = Vec::new();
                for line in calls.lines().filter(|line| !line.trim().is_empty()) {
                    let mut step: Value = serde_json::from_str(line)?;
                    let only = step.as_object_mut().and_then(|o| o.remove("prompt"));
                    if only.is_some_and(|only| only != json!(prompts)) {
                        continue;
                    }
                    if let Some(name) = step["wait"].as_str() {
                        wait_file(name);
                    } else if step["close"] == true {
                        mcp = None;
                    } else if step["cancel"] == true {
                        let last = mcp.as_mut().zip(sent.pop());
                        if let Some((relay, id)) = last {
                            relay.cancel(id);
                        }
                    } else if let Some(call) = step.get("send").cloned() {
                        sent.extend(mcp.as_mut().and_then(|m| m.request("tools/call", call)));
                    } else if let Some(body) = step.get("update").cloned() {
                        send(&mut out, &update(&sid, body))?;
                    } else {
                        let answer = mcp.as_mut().and_then(|m| m.ask("tools/call", step));
                        writeln!(results, "{}", answer.unwrap_or_default())?;
                    }
                }
                send(&mut out, &chunk(&sid, false, "done"))?;
                send(&mut out, &prompt_done(id, None)?)?;
            }
            "session/prompt" if params["prompt"][0]["text"] == "/compact" => {
                send(&mut out, &chunk(&sid, false, "CANARY compact reply"))?;
                send(&mut out, &chunk(&sid, true, "CANARY compact thought"))?;
                let used = json!({"sessionUpdate": "usage_update", "used": 60000, "size": 200000});
                send(&mut out, &update(&sid, used))?;
                match scenario.as_str() {
                    "compact-esc" => pending = Some(id.clone()),
                    "compact-error" => send(&mut out, &err(id, -32005, "CANARY-compact-err"))?,
                    "compact-refusal" => send(&mut out, &prompt_done(id, Some("refusal"))?)?,
                    _ => send(&mut out, &counted(id, None, [2446, 9300, 334, 34])?)?,
                }
            }
            "session/prompt" if scenario.starts_with("usage") => {
                send(&mut out, &chunk(&sid, false, "counted"))?;
                let done = counted(id, scenario.strip_prefix("usage-"), [2102, 7118, 120, 85])?;
                send(&mut out, &done)?;
            }
            "session/prompt" if scenario == "empty-text" || scenario.starts_with("stop-") => {
                let stop = scenario.strip_prefix("stop-");
                let text = if stop.is_some() { "reply" } else { "" };
                send(&mut out, &chunk(&sid, false, text))?;
                send(&mut out, &prompt_done(id, stop)?)?;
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
                maybe_finish(
                    &mut out,
                    &scenario,
                    &sid,
                    &mut pending,
                    &waiting,
                    saw_cancel,
                )?;
            }
            _ => send(&mut out, &err(id, -32601, "method not found"))?,
        }
    }
    Ok(())
}
