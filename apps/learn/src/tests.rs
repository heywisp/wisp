use super::*;

#[path = "../web/tests/support/agent.rs"]
mod agent;
#[path = "../web/tests/support/client.rs"]
#[allow(dead_code, reason = "the page tests use the rest of these helpers")]
mod client;

fn flow(name: &str) -> String {
    std::fs::read_to_string(Path::new(FLOW).join(name)).unwrap()
}

#[test]
fn the_flow_names_the_hand_off_labels_and_ignores_its_private_files() {
    use wisp_tool_text::voice::{ASKED, CUT_OFF, EARLIER, HEARD, SAID, TAPPED, finished};
    let brain = flow("BRAIN.md");
    for label in [HEARD, SAID, TAPPED, ASKED, CUT_OFF] {
        assert!(brain.contains(&format!("`{label}`")), "{label}: {brain}");
    }
    let changed = finished(wisp_plugin_page::NAME);
    for quoted in [changed.as_str(), EARLIER] {
        assert!(
            flow("VOICE.md").contains(&format!("`{quoted}`")),
            "{quoted}"
        );
    }
    use wisp_core::secrets::{CREDENTIALS, LOCK_FILE, OAUTH};
    let files = ["config.toml", CREDENTIALS, LOCK_FILE].map(|file| format!("/{file}"));
    let folders = [OAUTH, FOLDER].map(|folder| format!("/{folder}/"));
    let ignored: Vec<String> = files.into_iter().chain(folders).collect();
    assert_eq!(flow(".gitignore").lines().collect::<Vec<_>>(), ignored);
}

#[cfg(unix)]
#[test]
fn the_flows_settings_are_given_from_its_folder_and_never_name_an_account() {
    use wisp_protocol::settings::{SettingValue, Target};
    use wisp_start::flow::package;

    let flow = std::fs::canonicalize(FLOW).unwrap();
    let label = Path::new("interactive_education");
    let (flags, _, place) = package(&flow, label).unwrap();
    let given = |name| {
        flags
            .iter()
            .find(|given| matches!(&given.target, Target::Name(spec) if spec.name == name))
            .unwrap()
    };
    let voice = given(names::VOICE_INSTRUCTIONS);
    let file = flow.join("VOICE.md");
    let shown = voice.target.spec().shown(&voice.value);
    assert_eq!(shown, "interactive_education/VOICE.md");
    assert!(!shown.contains(flow.to_str().unwrap()));
    assert_eq!(voice.origin, "interactive_education/settings.toml");
    assert_eq!(place.voice.as_deref(), Some(file.as_path()));
    assert_eq!(
        given(names::PRESET).value,
        SettingValue::Text("brain".into())
    );
    let scratch = tempfile::tempdir().unwrap();
    for accounts in [
        "[voice]\nendpoint = \"talk\"\n",
        "default = \"gw\"\n[endpoints.gw]\nauth = \"bearer\"\nkey_env = \"GW_TOKEN\"\nurl = \"http://127.0.0.1:9\"\n",
        "[endpoints.gw]\nauth = \"bearer\"\nkey_env = \"GW_TOKEN\"\nurl = \"http://127.0.0.1:9\"\n",
    ] {
        std::fs::write(scratch.path().join(SETTINGS), accounts).unwrap();
        assert_eq!(
            package(&scratch.path().canonicalize().unwrap(), label)
                .err()
                .as_deref(),
            Some("the flow's settings can't hold accounts"),
            "{accounts}"
        );
    }
}

#[test]
fn a_withdrawn_switch_writes_the_lessons_pair_back_over_its_pick() {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join(SETTINGS);
    let changed = |withdrawn: Option<&str>, model: &str| -> AgentEvent {
        let mut event = serde_json::json!({"type": "settings_changed", "answers": 7,
            "endpoint": "gw", "model": model, "effort": "low", "cache": {"type": "kept"},
            "changes": [{"target": {"name": "model"}, "value": {"kind": "text", "text": model},
                "layer": "session", "when": "next_turn"}]});
        if let Some(why) = withdrawn {
            event["withdrawn"] = serde_json::json!(why);
            event.as_object_mut().unwrap().remove("answers");
        }
        serde_json::from_value(event).unwrap()
    };
    remember(&changed(None, "claude-sonnet-5-5"), &file).unwrap();
    let picked = "account = \"gw\"\nmodel = \"claude-sonnet-5-5\"\n";
    assert_eq!(std::fs::read_to_string(&file).unwrap(), picked);
    let back = changed(Some("switch_compaction_failed"), "claude-opus-5-5");
    remember(&back, &file).unwrap();
    let restored = "account = \"gw\"\nmodel = \"claude-opus-5-5\"\n";
    assert_eq!(std::fs::read_to_string(&file).unwrap(), restored);
    for mut event in [
        changed(None, "nightly[redacted]build"),
        changed(Some("switch_compaction_failed"), "claude-haiku-5-5"),
    ] {
        if let AgentEvent::SettingsChanged {
            withdrawn: Some(_),
            endpoint,
            ..
        } = &mut event
        {
            *endpoint = "work-[redacted]".into();
        }
        remember(&event, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), restored);
    }
    let late_switch = changed(None, "nightly-lessonholdq-build");
    let mut late_withdrawal = changed(Some("switch_compaction_failed"), "claude-haiku-5-5");
    if let AgentEvent::SettingsChanged { endpoint, .. } = &mut late_withdrawal {
        *endpoint = "work-lessonholdq-east".into();
    }
    let mut snapshot: wisp_protocol::settings::SettingsSnapshot = serde_json::from_value(serde_json::json!({
        "answers":7,"context":{"endpoint":"work-lessonholdq-east","model":"opus","max_tokens":1},
        "file":{"type":"missing"},"settings":[]
    })).unwrap();
    assert_eq!(scrub::settings(&snapshot), snapshot);
    wisp_core::session::register_secrets(["lessonholdq".to_owned()]);
    for event in [late_switch, late_withdrawal] {
        remember(&event, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), restored);
    }
    let shown = scrub::settings(&snapshot);
    snapshot.context.endpoint = wisp_protocol::NOT_SHOWN.into();
    assert_eq!(shown, snapshot);
}

#[test]
fn the_replayed_lesson_is_scrubbed_after_a_late_secret() {
    use wisp_core::session::{REDACTED, register_secrets};
    use wisp_start::scrub::testing::{CANARY, queued, scrub};

    let mut opening: wisp_protocol::Opening = serde_json::from_str(include_str!(
        "../../../crates/wisp-protocol/tests/fixtures/opening.json"
    ))
    .unwrap();
    let view = SessionView {
        events: queued(),
        ..SessionView::default()
    };
    let short = "LessonQ4";
    opening.model = format!("nightly{short}build");
    opening.start = Some(wisp_protocol::StartSaid {
        warnings: vec![format!("{CANARY}: {}", opening.model)],
        ..Default::default()
    });
    register_secrets([CANARY.to_owned(), short.to_owned()]);
    let (opening, view) = scrub().opened(&opening, Some(view));
    assert_eq!(opening.model, "nightly[redacted]build");
    assert_eq!(
        opening.start.unwrap().warnings,
        ["[redacted]: nightly[redacted]build"]
    );
    let events = replayed(view);
    let shown = serde_json::to_string(&events).unwrap();
    assert!(!shown.contains(CANARY), "{shown}");
    assert_eq!(shown.matches(REDACTED).count(), 6, "{shown}");
    assert!(replayed(None).is_empty());
}

#[tokio::test]
async fn the_page_and_show_get_only_scrubbed_calls_after_a_late_secret() {
    use agent::{describe, page_call, page_done, port};
    use futures::StreamExt;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;
    use wisp_core::session::{REDACTED, register_secrets};
    use wisp_start::scrub::testing::{CANARY, scrub};

    let raw = || json!({"html": format!("<p>{CANARY}</p>")});
    let view = SessionView {
        events: vec![page_call("old", raw()), page_done("old", false)],
        ..SessionView::default()
    };
    let opening: wisp_protocol::Opening = serde_json::from_str(include_str!(
        "../../../crates/wisp-protocol/tests/fixtures/opening.json"
    ))
    .unwrap();
    let (commands, mut asked) = mpsc::channel(1);
    let (emit, events) = mpsc::channel(8);
    let (up, _heard) = mpsc::channel(1);
    let (_down, lane_down) = mpsc::channel(1);
    let (stop, stopped) = oneshot::channel::<()>();
    let (told, address) = oneshot::channel::<String>();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (heard, mut told) = (Arc::clone(&seen), Some(told));
    let show = move |shown: Shown<'_>| match shown {
        Shown::Address(line) => {
            if let Some(told) = told.take() {
                let _ = told.send(line.to_owned());
            }
        }
        Shown::Event(event) => heard.lock().unwrap().push(event.clone()),
    };
    let answer = emit.clone();
    tokio::spawn(async move { describe(&mut asked, &answer, "home", &[]).await });
    let setup = WebSetup {
        port: 0,
        folder: None,
        address: None,
    };
    let channels = Channels {
        commands,
        events,
        quit: None,
    };
    let stopping = async move {
        let _ = stopped.await;
    };
    let scrub = scrub();
    let (_, view) = scrub.opened(&opening, Some(view));
    let served = serve(
        setup,
        (view, scrub),
        channels,
        (up, lane_down),
        stopping,
        show,
    );
    let driving = async {
        let port = port(&address.await.unwrap());
        register_secrets([CANARY.to_owned()]);
        let host = format!("127.0.0.1:{port}");
        let mut socket = client::open(port, &host, Some(&format!("http://{host}")))
            .await
            .unwrap();
        for _ in 0..2 {
            client::next_text(&mut socket).await;
        }
        let requested = |call: &str| {
            json!({"type": "tool_call_requested", "call_id": call, "tool": "show_page",
                "input": {"html": format!("<p>{REDACTED}</p>")}})
        };
        assert_eq!(client::next_text(&mut socket).await, Some(requested("old")));
        client::next_text(&mut socket).await;
        emit.send(page_call("new", raw())).await.unwrap();
        assert_eq!(client::next_text(&mut socket).await, Some(requested("new")));
        let _ = stop.send(());
        while let Some(Ok(_)) = socket.next().await {}
        drop(emit);
    };
    let (served, ()) = tokio::join!(served, driving);
    assert_eq!(served, Ok(false));
    let shown = serde_json::to_string(&*seen.lock().unwrap()).unwrap();
    assert!(shown.contains("\"call_id\":\"new\""), "{shown}");
    assert!(!shown.contains(CANARY), "{shown}");
}

#[test]
fn a_kept_page_line_is_masked_against_a_secret_registered_after_it_was_kept() {
    use serde_json::json;
    use wisp_core::session::{REDACTED, register_secrets};

    let secret = "CANARYOpaque\"quoted\\later";
    let page = |value: Value| wisp_protocol::jsonl::line(&value).unwrap();
    let requested = page(json!({"type": "tool_call_requested", "call_id": "c1",
        "tool": "show_page", "input": {"html": format!("<p>{secret}</p>")}}));
    let finished = page(json!({"type": "tool_call_finished", "call_id": "c1",
        "outcome": {"status": "completed", "is_error": false}}));
    register_secrets([secret.to_owned(), "tool_call_requested".to_owned()]);
    let masked = redacted(&requested);
    assert!(!masked.contains("Opaque"), "{masked}");
    let kept = json!({"type": "tool_call_requested", "call_id": "c1", "tool": "show_page",
        "input": {"html": format!("<p>{REDACTED}</p>")}});
    assert_eq!(serde_json::from_str::<Value>(&masked).unwrap(), kept);
    assert_eq!(redacted(&finished), finished);
}
