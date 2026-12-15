use std::fs;
use std::path::Path;

use tokio::sync::oneshot;
use wisp_plugin_api::questions::{OpenBox, SecretOpen};
use wisp_protocol::log::{LogEvent, LogRecord, no_images, rebuild_history};
use wisp_protocol::{
    AgentPath, Answer, AttachRequestEnd, ContentBlock, Ends, Fact, KEY_MAX, MailId, MailKind,
    Question, QuestionOption, RewindPoint, Secret, SecretRequestEnd,
};

use super::attaching::{asking, background_terminal, logged, tool_text};
use super::resumed::{a_box_ends_on_resume, box_letters, reopened};
use super::*;
use crate::agent::Mail;
use crate::agent::question::ASK_LIMIT;
use crate::agent::testing::{script, texts, thinking};
use crate::agent::tool_tests::assert_extends;
use crate::agent::view::Leaving;
use crate::call::user::{AskReply, AskRequest, SecretReply};
use crate::test_guard::has_ctty;

const SECRET: &str = "hunter2-CANARY-0001";
const ONE_LINE: &str = "printf 'Password: '; stty -echo; read -r x; echo got-${#x}; if read -r -t 1 y; then echo extra-${#y}; else echo no-extra; fi; exec sleep 30";
const PROMPT: &str =
    "printf 'Password: '; stty -echo; read -r x; stty echo; echo got-${#x}; exec sleep 30";

fn asked(call_id: &str, show_start: u8) -> Step {
    uses(&[call(
        call_id,
        "ask_secret",
        json!({
            "process": 1,
            "name": "sudo password",
            "reason": "To run apt.",
            "show_start": show_start,
            "show_end": 4
        }),
    )])
}

const PIPE: &str = "read -r x; echo got-${#x}; exec sleep 30";

fn background_pipe(command: &str) -> Step {
    uses(&[call(
        "a",
        "bash",
        json!({"command": command, "run_in_background": true}),
    )])
}

fn withdraw(call_id: &str) -> Step {
    uses(&[call(call_id, "ask_secret", json!({"withdraw": true}))])
}

fn sent(h: &Harness) -> String {
    format!("{:?}", h.requests().last())
}

fn answer(call_id: &str, value: &str) -> ClientCommand {
    ClientCommand::AnswerSecret {
        call_id: call_id.into(),
        value: Secret::new(value),
    }
}

fn entering(commands: Vec<ClientCommand>) -> impl FnMut(&AgentEvent) -> Vec<ClientCommand> {
    move |e| match e {
        AgentEvent::SecretRequested { .. } => commands.clone(),
        _ => Vec::new(),
    }
}

fn no_box_closed(events: &[AgentEvent]) -> bool {
    !events
        .iter()
        .any(|e| matches!(e, AgentEvent::SecretRequestClosed { .. }))
}

fn closing(how: SecretRequestEnd) -> impl Fn(&[AgentEvent]) -> bool {
    move |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::SecretRequestClosed { how: h, .. } if *h == how))
    }
}

fn answered(how: SecretRequestEnd) -> impl Fn(&[AgentEvent]) -> bool {
    let ended = turns(1);
    let shut = closing(how);
    move |events| ended(events) && shut(events)
}

fn closed(events: &[AgentEvent], how: SecretRequestEnd) -> usize {
    position(
        events,
        |e| matches!(e, AgentEvent::SecretRequestClosed { call_id, how: h } if call_id == "b" && *h == how),
    )
}

fn files_hold(dir: &Path, canary: &str) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => files_hold(&path, canary),
            false => String::from_utf8_lossy(&fs::read(path).unwrap()).contains(canary),
        }
    })
}

#[tokio::test]
async fn a_secret_request_leaves_no_trace_of_the_value() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "secret-no-trace",
        vec![
            background_terminal(PROMPT),
            asked("b", 8),
            done("thanks"),
            done("noted"),
        ],
    );
    let react = entering(vec![answer("b", SECRET)]);
    let events = h
        .drive(
            vec![steer("go")],
            react,
            answered(SecretRequestEnd::Entered),
            PATIENT,
        )
        .await;
    let requested = position(&events, |e| {
        matches!(
            e,
            AgentEvent::SecretRequested { call_id, id: Some(1), destination: None, asked_by: None, name, reason, show }
                if call_id == "b" && name == "sudo password" && reason == "To run apt."
                    && *show == Ends { start: 8, end: 4 }
        )
    });
    let entered = closed(&events, SecretRequestEnd::Entered);
    assert!(requested < entered, "{events:#?}");
    let later = h.idle(Vec::new()).await;
    let typed = |e: &&AgentEvent| matches!(e, AgentEvent::ProcessOutput { text, .. } if text.contains("got-19"));
    assert!(events.iter().chain(&later).any(|e| typed(&e)), "{later:#?}");
    let events = [events, later].concat();
    let last = sent(&h);
    assert!(
        last.contains("typed it into process 1, then pressed Enter"),
        "{last}"
    );
    assert!(tool_text(&h, "b").contains("Asked. A box asking for"));
    let every_event = format!("{events:?}{}", serde_json::to_string(&events).unwrap());
    let every_request = h
        .provider
        .bodies()
        .iter()
        .map(ToString::to_string)
        .collect::<String>();
    let every_request = format!("{every_request}{:?}", h.requests());
    for place in [&every_event, &every_request, &logged(&h)] {
        assert!(!place.contains("CANARY"));
    }
    assert!(!logged(&h).contains("secret_request"));
    let boxes: Vec<_> = records(&h.store)
        .iter()
        .map(|r| serde_json::to_value(&r.event).unwrap())
        .filter(|event| event["type"] == "process_box_opened")
        .collect();
    assert_eq!(
        boxes,
        [json!({"type": "process_box_opened", "call_id": "b", "kind": "secret", "process": 1})]
    );
    assert!(logged(&h).contains("typed it into process 1, then pressed Enter"));
    assert!(!files_hold(&h._env.root, "CANARY"));
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn an_asked_secret_returns_at_once_and_the_typed_secret_comes_as_a_waking_letter() {
    if !have_bash() {
        return;
    }
    let mut h = asking(
        "secret-letter",
        vec![
            background_pipe(PIPE),
            asked("b", 0),
            done("asked"),
            done("noted"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(no_box_closed(&events), "{events:#?}");
    let result = tool_text(&h, "b");
    assert!(result.contains("Asked. A box asking for"), "{result}");
    assert!(result.contains("The box closes by itself after 10 minutes."));
    let later = h.idle(vec![answer("b", SECRET)]).await;
    assert!(
        closed(&later, SecretRequestEnd::Entered)
            < position(&later, |e| matches!(e, AgentEvent::TurnStarted { .. })),
        "{later:#?}"
    );
    assert_eq!(terminal(&later), 1, "{later:#?}");
    let last = sent(&h);
    assert!(
        last.contains("typed it into process 1, then pressed Enter"),
        "{last}"
    );
    assert!(!last.contains("CANARY"));
    assert_extends(&h.provider.texts());
    let output = pick!(&later, AgentEvent::ProcessOutput { text, .. } => text.clone()).concat();
    assert!(output.contains("got-19"), "{output}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_secret_echo_is_masked_in_tool_results_and_the_log() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let secret = "  CANARY-ask-secret-echoes-a-long-value  ";
    let replay: String = secret.bytes().map(|byte| format!("\\{byte:03o}")).collect();
    let echo = "printf 'Password: '; stty -echo; IFS= read -r x; stty echo; printf 'raw=<%s>\\ntrimmed=<%s>\\n' \"$x\" \"${x// /}\"; exec sleep 30";
    let mut h = asking(
        "secret-echo-masked",
        vec![
            background_terminal(echo),
            asked("b", 0),
            uses(&[call(
                "c",
                "process",
                json!({"id": 1, "wait_ms": 10_000, "until": "trimmed="}),
            )]),
            uses(&[call(
                "c2",
                "process",
                json!({"id": 1, "wait_ms": 10_000, "until": "trimmed="}),
            )]),
            uses(&[call("d", "process", json!({"id": 1, "signal": "kill"}))]),
            uses(&[call(
                "e",
                "bash",
                json!({"command": format!("printf '{replay}\\n'")}),
            )]),
            done("thanks"),
        ],
    );
    let react = entering(vec![answer("b", secret)]);
    let events = h
        .drive(
            vec![steer("go")],
            react,
            answered(SecretRequestEnd::Entered),
            PATIENT,
        )
        .await;
    closed(&events, SecretRequestEnd::Entered);
    let result = format!("{} {}", tool_text(&h, "c"), tool_text(&h, "c2"));
    assert!(result.contains("raw=<[redacted]>"), "{result}");
    assert!(result.contains("trimmed=<[redacted]>"), "{result}");
    assert!(
        result.contains(wisp_tool_text::output::HELD_KEY_NOTE),
        "{result}"
    );
    for place in [format!("{:?}", h.requests()), logged(&h)] {
        assert!(!place.contains("CANARY"), "{place}");
    }
    for event in &events {
        match event {
            AgentEvent::ToolCallFinished { result, .. } => {
                assert!(!format!("{result:?}").contains("CANARY"));
            }
            AgentEvent::ProcessOutput { text, .. } => assert!(!text.contains("CANARY")),
            _ => {}
        }
    }
    assert!(!files_hold(&h._env.root, "CANARY"));
    let later = tool_text(&h, "e");
    assert!(later.contains("[redacted]"), "{later}");
    assert!(
        later.contains(wisp_tool_text::output::HELD_KEY_NOTE),
        "{later}"
    );
}

#[tokio::test]
async fn a_short_typed_secret_masks_only_its_own_process() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let secret = "CANARYabc";
    let echo = "printf 'Password: '; stty -echo; read -r x; stty echo; printf 'echo=<%s>\\n' \"$x\"; exec sleep 30";
    let mut h = asking(
        "short-secret-echo",
        vec![
            background_terminal(echo),
            asked("b", 0),
            uses(&[call(
                "c",
                "process",
                json!({"id": 1, "wait_ms": 10_000, "until": "echo="}),
            )]),
            uses(&[call(
                "c2",
                "process",
                json!({"id": 1, "wait_ms": 10_000, "until": "echo="}),
            )]),
            uses(&[call("d", "bash", json!({"command": "printf CANARYabc"}))]),
            done("thanks"),
        ],
    );
    let events = h
        .drive(
            vec![steer("go")],
            entering(vec![answer("b", secret)]),
            answered(SecretRequestEnd::Entered),
            PATIENT,
        )
        .await;
    closed(&events, SecretRequestEnd::Entered);
    let result = format!("{} {}", tool_text(&h, "c"), tool_text(&h, "c2"));
    assert!(result.contains("echo=<[redacted]>"), "{result}");
    assert!(
        result.contains(wisp_tool_text::output::HELD_KEY_NOTE),
        "{result}"
    );
    let later = h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
    let events = [events, later].concat();
    let output: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProcessOutput { id: 1, text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        output.contains("[redacted]") && !output.contains(secret),
        "{output}"
    );
    assert_eq!(crate::session::held().mask(secret), secret);
    let other = tool_text(&h, "d");
    assert!(other.contains(secret), "{other}");
    assert!(
        !other.contains(wisp_tool_text::output::HELD_KEY_NOTE),
        "{other}"
    );
}

#[tokio::test]
async fn a_bad_or_unasked_answer_is_refused_and_the_request_stays_open() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut h = asking(
        "secret-refused",
        vec![
            background_terminal(ONE_LINE),
            asked("b", 0),
            done("thanks"),
            done("noted"),
        ],
    );
    let two_lines = format!("{SECRET}\nsecond");
    let react = entering(vec![
        answer("nope", SECRET),
        answer("b", &two_lines),
        answer("b", &"x".repeat(KEY_MAX + 1)),
        answer("b", "bell\u{7}CANARY"),
        answer("b", &format!("{SECRET}\n")),
    ]);
    let events = h
        .drive(
            vec![steer("go")],
            react,
            answered(SecretRequestEnd::Entered),
            PATIENT,
        )
        .await;
    let held = crate::session::held();
    assert_eq!(held.scrub(&two_lines), two_lines);
    assert_eq!(held.scrub(SECRET), SECRET);
    let refused = |what: &str| {
        (
            Some(RejectKind::BadAnswer),
            format!("secret for {what} refused"),
        )
    };
    assert_eq!(
        refused_kinds(&events),
        [
            (
                Some(RejectKind::UnknownId),
                "no secret request nope is open".to_owned()
            ),
            refused("b"),
            refused("b"),
            refused("b"),
        ]
    );
    let last_refusal = events
        .iter()
        .rposition(|e| matches!(e, AgentEvent::Rejected { .. }))
        .unwrap();
    assert!(
        last_refusal < closed(&events, SecretRequestEnd::Entered),
        "{events:#?}"
    );
    let log = logged(&h);
    assert!(log.contains("secret for b refused") && !log.contains("CANARY"));
    let output = |events: &[AgentEvent]| {
        pick!(events, AgentEvent::ProcessOutput { text, .. } => text.clone()).concat()
    };
    let mut events = events;
    if !output(&events).contains("extra") {
        let more = |seen: &[AgentEvent]| output(seen).contains("extra");
        events.extend(h.drive(Vec::new(), nothing, more, PATIENT).await);
    }
    let said = output(&events);
    assert!(
        said.contains("got-19") && said.contains("no-extra"),
        "{said}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
    let last = sent(&h);
    assert!(last.contains("typed it into process 1"), "{last}");
}

#[tokio::test]
async fn a_stop_or_the_process_end_closes_a_secret_request() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut stopped = asking(
        "secret-stopped",
        vec![background_terminal(PROMPT), asked("b", 0), done("ok")],
    );
    let react = entering(vec![ClientCommand::Cancel]);
    let events = stopped
        .drive(vec![steer("go")], react, turns(1), PATIENT)
        .await;
    closed(&events, SecretRequestEnd::Stopped);
    assert_eq!(terminal(&events), 1, "{events:#?}");
    let letter = wisp_tool_text::jobs::secret_closed("sudo password");
    assert_eq!(
        box_letters(&records(&stopped.store), "b"),
        [(letter.as_str(), false)]
    );
    stopped
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let ending = "printf 'Password: '; stty -echo; exec sleep 2";
    let mut ended = asking(
        "secret-ended",
        vec![background_terminal(ending), asked("b", 0), done("ok")],
    );
    let events = ended
        .drive(
            vec![steer("go")],
            nothing,
            closing(SecretRequestEnd::ProcessEnded),
            PATIENT,
        )
        .await;
    closed(&events, SecretRequestEnd::ProcessEnded);
    let said = logged(&ended);
    assert!(
        said.contains("ended before the user entered the secret"),
        "{said}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::SecretRequestClosed { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_secret_the_program_would_not_take_closes_the_box_not_typed_with_a_waking_letter() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let flag = std::env::temp_dir().join(format!("wisp-echo-back-{}", std::process::id()));
    let echoing = format!(
        "printf 'Password: '; stty -echo; while [ ! -e {} ]; do sleep 0.05; done; stty echo; echo flipped; exec sleep 30",
        flag.display()
    );
    let mut h = asking(
        "secret-not-typed",
        vec![
            background_terminal(&echoing),
            asked("b", 0),
            done("asked"),
            done("noted"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(no_box_closed(&events), "{events:#?}");
    fs::write(&flag, "").unwrap();
    let flipped = |seen: &[AgentEvent]| {
        pick!(seen, AgentEvent::ProcessOutput { text, .. } => text.clone())
            .concat()
            .contains("flipped")
    };
    let back = h.drive(Vec::new(), nothing, flipped, PATIENT).await;
    assert!(flipped(&back), "{back:#?}");
    fs::remove_file(&flag).unwrap();
    let later = h.idle(vec![answer("b", SECRET)]).await;
    closed(&later, SecretRequestEnd::NotTyped);
    assert_eq!(terminal(&later), 1, "{later:#?}");
    let last = sent(&h);
    assert!(
        last.contains("Not typed: process 1's terminal would show"),
        "{last}"
    );
    assert!(!logged(&h).contains("CANARY"));
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_takeover_keeps_the_box_open_and_the_snapshot_resends_it() {
    if !have_bash() {
        return;
    }
    let mut h = asking(
        "secret-takeover",
        vec![
            background_pipe(PIPE),
            asked("b", 0),
            done("asked"),
            done("noted"),
        ],
    );
    let takeover = |e: &AgentEvent| match e {
        AgentEvent::SecretRequested { .. } => vec![
            ClientCommand::WindowOpened,
            ClientCommand::DescribeSession {
                request: RequestId(9),
                tail: false,
            },
        ],
        _ => Vec::new(),
    };
    let described = |seen: &[AgentEvent]| {
        turns(1)(seen)
            && seen
                .iter()
                .any(|e| matches!(e, AgentEvent::SessionSnapshot { .. }))
    };
    let events = h
        .drive(vec![steer("go")], takeover, described, PATIENT)
        .await;
    assert!(no_box_closed(&events), "{events:#?}");
    let resent = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::SessionSnapshot { state, .. } => Some(state),
            _ => None,
        })
        .flatten()
        .any(|e| matches!(e, AgentEvent::SecretRequested { call_id, .. } if call_id == "b"));
    assert!(resent, "{events:#?}");
    let later = h.idle(vec![answer("b", SECRET)]).await;
    closed(&later, SecretRequestEnd::Entered);
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

async fn unanswered(
    name: &str,
    react: impl FnMut(&AgentEvent) -> Vec<ClientCommand>,
    how: SecretRequestEnd,
    quiet: Duration,
) -> (Harness, Vec<AgentEvent>) {
    let mut h = asking(
        name,
        vec![
            background_terminal(PROMPT),
            asked("b", 0),
            done("ok"),
            done("noted"),
        ],
    );
    let events = h.drive(vec![steer("go")], react, closing(how), quiet).await;
    closed(&events, how);
    (h, events)
}

#[tokio::test]
async fn a_message_or_a_report_or_a_lost_window_ends_a_secret_box() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut steered = asking(
        "secret-steered",
        vec![
            background_terminal(PROMPT),
            asked("b", 0),
            done("ok"),
            done("noted"),
        ],
    );
    let events = steered
        .drive(
            vec![steer("go")],
            entering(vec![steer("hurry")]),
            turns(1),
            PATIENT,
        )
        .await;
    assert!(no_box_closed(&events), "{events:#?}");
    let last = sent(&steered);
    assert!(last.contains("hurry"), "{last}");
    steered
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let mut reported = asking(
        "secret-reported",
        vec![
            background_terminal(PROMPT),
            asked("b", 0),
            done("ok"),
            done("noted"),
        ],
    );
    let (mail, to) = (reported.agent.mail_sender(), reported.agent.path());
    let react = move |e: &AgentEvent| {
        if matches!(e, AgentEvent::SecretRequested { .. }) {
            let report = Mail {
                id: MailId("r1".into()),
                from: AgentPath::new("/coder"),
                to: to.clone(),
                kind: MailKind::Report,
                wake: true,
                secretless: false,
                text: "the build finished".into(),
                checklist_spans: Vec::new(),
            };
            mail.send(report).unwrap();
        }
        Vec::new()
    };
    let events = reported
        .drive(vec![steer("go")], react, turns(2), PATIENT)
        .await;
    assert!(no_box_closed(&events), "{events:#?}");
    let last = sent(&reported);
    assert!(last.contains("the build finished"), "{last}");
    reported
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let (mut gone, _) = unanswered(
        "secret-window-gone",
        entering(vec![ClientCommand::WindowGone]),
        SecretRequestEnd::WindowGone,
        PATIENT,
    )
    .await;
    let said = logged(&gone);
    assert!(
        said.contains("the screen showing this chat closed"),
        "{said}"
    );
    gone.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_secret_box_closes_at_the_time_limit() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let start = tokio::time::Instant::now();
    let (mut h, seen) = unanswered(
        "secret-time",
        nothing,
        SecretRequestEnd::Expired,
        ASK_LIMIT * 2,
    )
    .await;
    assert!(start.elapsed() >= ASK_LIMIT, "{:?}", start.elapsed());
    let later = [seen, h.idle(Vec::new()).await].concat();
    assert_eq!(terminal(&later), 2, "{later:#?}");
    let last = sent(&h);
    assert!(
        last.contains("nobody entered the secret for process 1 within 10 minutes"),
        "{last}"
    );
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_secret_box_closes_at_the_time_limit_during_a_retry_wait() {
    if !have_bash() {
        return;
    }
    let mut h = asking(
        "secret-time-retry",
        vec![
            background_pipe(PIPE),
            asked("b", 0),
            turned_away(),
            turned_away(),
            turned_away(),
            done("ok"),
            done("noted"),
        ],
    );
    h.agent.retry = crate::agent::retry::RetryPolicy {
        step_retries: Some(5),
        base_delay: Duration::from_secs(200),
        jitter: || 0.0,
        busy_window: Some(Duration::ZERO),
        ..crate::agent::retry::RetryPolicy::default()
    };
    let start = tokio::time::Instant::now();
    let events = h
        .drive(
            vec![steer("go")],
            nothing,
            closing(SecretRequestEnd::Expired),
            ASK_LIMIT * 4,
        )
        .await;
    closed(&events, SecretRequestEnd::Expired);
    let elapsed = start.elapsed();
    assert!(
        (ASK_LIMIT..ASK_LIMIT + Duration::from_secs(60)).contains(&elapsed),
        "{elapsed:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Retrying { .. })),
        "{events:#?}"
    );
    assert_eq!(terminal(&events), 0, "{events:#?}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

fn form() -> Vec<Question> {
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: String::new(),
    };
    vec![Question {
        header: "Plan".into(),
        question: "Which plan should go ahead?".into(),
        options: vec![option("Keep"), option("Change")],
        multi_select: false,
        source: None,
    }]
}

#[tokio::test]
async fn a_second_box_is_busy_withdraw_closes_the_first_without_a_letter_and_a_form_still_opens() {
    if !have_bash() {
        return;
    }
    let mut h = asking(
        "secret-busy",
        vec![
            background_pipe(PIPE),
            asked("b", 0),
            asked("c", 0),
            withdraw("d"),
            withdraw("w"),
            asked("e", 0),
            done("ok"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    let busy = tool_text(&h, "c");
    assert!(busy.contains("for process 1 is still open"), "{busy}");
    assert!(tool_text(&h, "d").contains(wisp_tool_text::jobs::SECRET_WITHDRAWN));
    assert!(tool_text(&h, "w").contains(wisp_tool_text::jobs::SECRET_NOTHING_OPEN));
    assert!(tool_text(&h, "e").contains("Asked. A box asking for"));
    let withdrawn = position(&events, |e| {
        matches!(
            e,
            AgentEvent::SecretRequestClosed { call_id, how: SecretRequestEnd::Withdrawn } if call_id == "b"
        )
    });
    let reopened_at = position(
        &events,
        |e| matches!(e, AgentEvent::SecretRequested { call_id, .. } if call_id == "e"),
    );
    assert!(withdrawn < reopened_at, "{events:#?}");
    assert!(!logged(&h).contains("wisp-question-"));
    let saved = records(&h.store);
    let mut back = reopened("secret-withdraw-back", vec![done("back")], &saved);
    back.run(vec![steer("back")], 1).await;
    assert!(box_letters(&records(&back.store), "b").is_empty());
    let (shown, mut seen) = mpsc::channel(16);
    let (reply, mut waiting) = oneshot::channel();
    let questions = form();
    let tool = crate::tool::testkit::ask_user();
    let opener = (&tool, &Value::Null);
    h.agent
        .open_request(
            "f",
            opener,
            AskRequest::Questions { questions, reply },
            &shown,
        )
        .await;
    let opened: Vec<AgentEvent> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    assert!(
        opened
            .iter()
            .any(|e| matches!(e, AgentEvent::QuestionAsked { call_id, .. } if call_id == "f")),
        "{opened:#?}"
    );
    assert!(waiting.try_recv().is_err());
    let (reply, server) = oneshot::channel();
    let request = AskRequest::Secret {
        destination: wisp_protocol::SecretDestination {
            server: "srv".into(),
            command: None,
        },
        asked_by: None,
        name: "KEY".into(),
        reason: "to connect".into(),
        show: Ends::default(),
        reply,
    };
    h.agent.open_request("g", opener, request, &shown).await;
    assert_eq!(server.await.unwrap(), SecretReply::Busy);
    h.agent.stop_requests(&shown).await;
    assert_eq!(waiting.await.ok(), None::<AskReply>);
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_secret_box_closes_without_mail_when_its_retained_owner_or_tool_is_off() {
    if !have_bash() {
        return;
    }
    for off in ["plugin", "tool"] {
        let mut h = asking(
            &format!("secret-{off}-off"),
            vec![
                background_pipe(PIPE),
                asked("b", 0),
                done("ok"),
                done("later"),
            ],
        );
        let events = h.run(vec![steer("go")], 1).await;
        assert!(events.iter().any(|event| matches!(event, AgentEvent::SecretRequested { call_id, .. } if call_id == "b")), "{events:#?}");
        h.run(vec![steer("later")], 1).await;
        assert_eq!(h.agent.boxed_process(), Some(1), "{off}");
        if off == "plugin" {
            h.agent.hooks.switches.off.insert("secret".to_owned());
        } else {
            h.agent.toolbox.set_enabled("ask_secret", false);
        }
        assert!(h.agent.runnable_tool("ask_secret").is_some(), "{off}");

        let (shown, mut seen) = mpsc::channel(16);
        h.agent
            .close_box(SecretRequestEnd::Stopped, None, &shown)
            .await;
        let events: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
        closed(&events, SecretRequestEnd::Stopped);
        assert_eq!(h.agent.inbox.waiting_mail_len(), 0, "{off}");
        for turn in [2, 1] {
            let events = rewind_secret(&mut h, turn).await;
            assert!(no_box_closed(&events), "{off}, turn {turn}: {events:#?}");
            let mut back = reopened("box-resume-no-letter", Vec::new(), &records(&h.store));
            let (shown, _seen) = mpsc::channel(128);
            back.agent.start_log(&shown).await;
            assert!(
                box_letters(&records(&back.store), "b").is_empty(),
                "{off}, turn {turn}"
            );
        }
        stop_box_process(&mut h).await;
    }
}

#[tokio::test]
async fn a_process_gone_when_a_secret_box_opens_sends_its_letter_at_once()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;

    use wisp_plugin_testkit::host::{FakeCall, FakeHost};

    use crate::call::user::UserChannel;

    let (asks, mut requests) = mpsc::channel(1);
    let user = UserChannel::new(asks);
    let host = Arc::new(FakeHost {
        secret_post: Some(Arc::new(move |ask| {
            let user = user.clone();
            Box::pin(async move { user.post_secret(ask).await })
        })),
        ..FakeHost::default()
    });
    let tools = crate::tool::testkit::start(
        vec![(
            wisp_plugin_secret::MANIFEST.to_owned(),
            Arc::new(move |_| Arc::new(wisp_plugin_secret::AskSecret::new(host.clone()))),
        )],
        &["ask_secret"],
    );
    let mut h = jobs_with("secret-immediate-end", Vec::new(), true, tools, GRACE);
    h.agent = h.agent.with_user_input(true);
    let (shown, mut seen) = mpsc::channel(16);
    h.agent.window_opened(&shown).await;
    let tool = h
        .agent
        .runnable_tool("ask_secret")
        .ok_or("missing ask_secret tool")?
        .clone();
    let input = json!({"process": 7, "name": "login", "reason": "to sign in"});
    let prepared = tool.prepare(&input).await.map_err(|err| err.message)?;
    let ctx = FakeCall {
        id: "b".into(),
        ..FakeCall::default()
    };
    let mut run = tool.tool().plugin().run(prepared.into_plugin(), &ctx);
    assert!(
        futures::poll!(&mut run).is_pending(),
        "run must wait for its post reply"
    );
    let request = requests.try_recv()?;
    tokio::time::timeout(
        PATIENT,
        h.agent
            .open_request(&ctx.id, (&tool, &input), request, &shown),
    )
    .await?;
    let events: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    let opened = position(&events, |e| {
        matches!(e, AgentEvent::SecretRequested { id: Some(7), .. })
    });
    assert!(
        opened < closed(&events, SecretRequestEnd::ProcessEnded),
        "{events:#?}"
    );
    let said = logged(&h);
    assert!(
        said.contains("Process 7 ended before the user entered the secret, so nothing was typed."),
        "{said}"
    );
    assert_eq!(
        tokio::time::timeout(PATIENT, run).await?.result,
        Some(wisp_tool_text::jobs::secret_asked("login", 7, false))
    );
    Ok(())
}

#[tokio::test]
async fn a_secret_and_a_take_over_request_are_each_busy_while_the_other_is_open() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let attach = |id: &str| {
        uses(&[call(
            id,
            "process",
            json!({"id": 1, "ask_user_to_attach": "a login"}),
        )])
    };
    let mut h = asking(
        "secret-and-attach-busy",
        vec![
            background_terminal(PROMPT),
            attach("t"),
            asked("b", 0),
            uses(&[call("c", "process", json!({"id": 1, "withdraw": true}))]),
            asked("d", 0),
            attach("e"),
            withdraw("f"),
            done("ok"),
        ],
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    let asked = tool_text(&h, "t");
    assert!(
        asked.contains("Asked. Your request to type into process 1"),
        "{asked}"
    );
    let busy = tool_text(&h, "b");
    assert!(
        busy.contains(&wisp_tool_text::jobs::box_busy(Some(&OpenBox::Attach(1)))),
        "{busy}"
    );
    assert!(tool_text(&h, "c").contains("Withdrawn: the user no longer sees your request"));
    assert!(tool_text(&h, "d").contains("Asked. A box asking for"));
    let busy = tool_text(&h, "e");
    let named = OpenBox::Secret(SecretOpen {
        name: "sudo password".to_owned(),
        process: 1,
    });
    let named = wisp_tool_text::jobs::box_busy(Some(&named)).replace('"', "\\\"");
    assert!(busy.contains(&named), "{busy}");
    assert!(tool_text(&h, "f").contains(wisp_tool_text::jobs::SECRET_WITHDRAWN));
    let attach_shown = position(
        &events,
        |e| matches!(e, AgentEvent::AttachRequested { call_id, .. } if call_id == "t"),
    );
    let attach_withdrawn = position(&events, |e| {
        matches!(
            e,
            AgentEvent::AttachRequestClosed { call_id, how: AttachRequestEnd::Withdrawn } if call_id == "t"
        )
    });
    let secret_shown = position(
        &events,
        |e| matches!(e, AgentEvent::SecretRequested { call_id, .. } if call_id == "d"),
    );
    assert!(attach_shown < attach_withdrawn && attach_withdrawn < secret_shown);
    assert!(!logged(&h).contains("wisp-question-"));
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test]
async fn a_quit_with_a_box_open_delivers_its_letter_once_after_resume() {
    if !have_bash() {
        return;
    }
    let tools = job_tools().with_entries([crate::tool::testkit::ask_user()]);
    let ask = |id: &str| uses(&[call(id, "ask_user", crate::agent::tests::question())]);
    let mut h = jobs_with(
        "secret-quit",
        vec![
            background_pipe(PIPE),
            ask("q1"),
            asked("b", 0),
            done("asked"),
            done("noted"),
        ],
        true,
        tools,
        GRACE,
    );
    h.agent = h.agent.with_user_input(true);
    let first = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(no_box_closed(&first), "{first:#?}");
    let command = ClientCommand::Answer {
        call_id: "q1".into(),
        answers: vec![Answer::choose(0)],
    };
    h.drive(vec![command], nothing, turns(2), PATIENT).await;
    let killed = records(&h.store);
    let (events, mut shown) = mpsc::channel(16);
    h.agent.window_left(&events, Leaving::Ending).await;
    let told: Vec<AgentEvent> = std::iter::from_fn(|| shown.try_recv().ok()).collect();
    let ended = pick!(&told, AgentEvent::SecretRequestClosed { how, .. } => *how);
    assert_eq!(ended, [SecretRequestEnd::Interrupted]);
    a_box_ends_on_resume(
        &killed,
        None,
        &records(&h.store),
        &wisp_tool_text::jobs::secret_interrupted(1),
    )
    .await;
}

fn request_letters(h: &Harness, expected: &str) -> usize {
    h.requests()
        .pop()
        .unwrap()
        .into_iter()
        .flat_map(|message| message.content)
        .filter(|block| matches!(block, ContentBlock::Text { text } if text == expected))
        .count()
}

async fn rewind_secret(h: &mut Harness, turn: u64) -> Vec<AgentEvent> {
    let request = RequestId(turn);
    let rewound = |events: &[AgentEvent]| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Rewound { answers: Some(id), .. } if *id == request))
    };
    let events = h
        .drive(
            vec![ClientCommand::Rewind {
                to: RewindPoint::Turn { turn },
                request,
            }],
            nothing,
            rewound,
            PATIENT,
        )
        .await;
    assert!(rewound(&events), "{events:#?}");
    events
}

async fn cancel_box(h: &mut Harness, letter: &str) {
    let accepted = |events: &[AgentEvent]| {
        events.iter().any(|e| {
            matches!(e, AgentEvent::InputAccepted { text, from: Some(from), .. }
            if text == letter && from.kind == MailKind::Question && from.mail.0 == "b")
        })
    };
    let events = h
        .drive(vec![ClientCommand::Cancel], nothing, accepted, PATIENT)
        .await;
    assert!(accepted(&events), "{events:#?}");
    closed(&events, SecretRequestEnd::Stopped);
    assert_eq!(terminal(&events), 0);
}

async fn stop_box_process(h: &mut Harness) {
    let ended = process_ended(1);
    let stopped = |events: &[AgentEvent]| {
        ended(events)
            || events.iter().any(|event| {
                matches!(
                    event,
                    AgentEvent::Rejected {
                        kind: Some(RejectKind::ProcessEnded),
                        ..
                    }
                )
            })
    };
    let events = h
        .drive(
            vec![ClientCommand::StopProcess { id: 1 }],
            nothing,
            stopped,
            PATIENT,
        )
        .await;
    assert!(stopped(&events), "{events:#?}");
}

#[tokio::test]
async fn a_rewind_past_ask_secret_withdraws_its_box() {
    if !have_bash() {
        return;
    }
    for (waiting, mixed) in [(false, false), (true, false), (true, true)] {
        let mut plan = vec![background_pipe(PIPE)];
        if mixed {
            plan.push(uses(&[call(
                "b",
                "ask_user",
                crate::agent::tests::question(),
            )]));
        }
        plan.extend([
            done("one"),
            asked("b", 0),
            done("asked"),
            done("later"),
            done("after"),
        ]);
        let tools = job_tools().with_entries([crate::tool::testkit::ask_user()]);
        let mut h = jobs_with("secret-rewind", plan, true, tools, GRACE);
        h.agent = h.agent.with_user_input(true);
        h.run(vec![steer("first")], 1).await;
        let events = h.run(vec![steer("second")], 1).await;
        assert!(no_box_closed(&events), "{events:#?}");
        let expected = if waiting {
            let letter = wisp_tool_text::jobs::secret_closed("sudo password");
            cancel_box(&mut h, &letter).await;
            assert_eq!(h.agent.inbox.mail_ids().len(), 1 + usize::from(mixed));
            letter
        } else {
            h.run(vec![steer("later")], 1).await;
            let kept = rewind_secret(&mut h, 3).await;
            assert!(no_box_closed(&kept), "{kept:#?}");
            assert!(h.agent.boxed_process().is_some());
            wisp_tool_text::jobs::secret_interrupted(1)
        };
        let waiting_ids = h.agent.inbox.mail_ids();
        let back = rewind_secret(&mut h, 2).await;
        if waiting {
            assert!(no_box_closed(&back), "{back:#?}");
            let dropped: Vec<_> = waiting_ids
                .into_iter()
                .map(|id| (vec![id], WithdrawnBy::Rewound))
                .collect();
            assert_eq!(withdrawn(&back), dropped);
        } else {
            closed(&back, SecretRequestEnd::Withdrawn);
        }
        assert!(h.agent.inbox.mail_ids().is_empty());
        let saved = records(&h.store);
        let no_letter = |records: &[LogRecord]| {
            !records
                .iter()
                .any(|r| matches!(&r.event, LogEvent::InputAccepted { from: Some(_), .. }))
        };
        if !waiting {
            assert!(no_letter(&saved));
        }
        let cut = saved
            .iter()
            .rposition(|r| matches!(&r.event, LogEvent::Rewound { .. }))
            .unwrap();
        assert!(matches!(
            saved[cut + 1].event,
            LogEvent::InputWithdrawn {
                by: WithdrawnBy::Rewound,
                ..
            } | LogEvent::ProcessBoxWithdrawn { .. }
        ));
        for end in [cut, cut + 1, saved.len()] {
            let mut resumed = reopened("secret-rewind-back", vec![done("back")], &saved[..end]);
            resumed.run(vec![steer("back")], 1).await;
            assert_eq!(
                request_letters(&resumed, &expected),
                usize::from(end == cut)
            );
            if end > cut && !waiting {
                assert!(no_letter(&records(&resumed.store)));
                assert!(resumed.agent.inbox.mail_ids().is_empty());
            }
        }
        h.run(vec![steer("after")], 1).await;
        assert_eq!(request_letters(&h, &expected), 0);
        if !waiting {
            assert!(no_letter(&records(&h.store)));
        }
        stop_box_process(&mut h).await;
    }
}

#[tokio::test]
async fn a_rewind_keeps_a_waiting_secret_box_letter() {
    if !have_bash() {
        return;
    }
    let mut h = asking(
        "secret-rewind-letter",
        vec![
            background_pipe(PIPE),
            asked("b", 0),
            done("asked"),
            done("later"),
            done("again"),
        ],
    );
    h.run(vec![steer("first")], 1).await;
    let prefix = h.provider.texts().pop().unwrap();
    h.run(vec![steer("second")], 1).await;
    let letter = wisp_tool_text::jobs::secret_closed("sudo password");
    cancel_box(&mut h, &letter).await;
    let accepted = records(&h.store);
    assert_eq!(box_letters(&accepted, "b"), [(letter.as_str(), false)]);
    let mut resumed_before = reopened("kept-secret-before-rewind", vec![done("back")], &accepted);
    for agent in [&mut h, &mut resumed_before] {
        let back = rewind_secret(agent, 2).await;
        assert!(
            back.iter()
                .any(|e| matches!(e, AgentEvent::Rewound { returned, .. }
            if returned.iter().all(|input| input.id != id("wisp-question-1"))))
        );
        assert_eq!(agent.agent.inbox.mail_ids(), ids(&["wisp-question-1"]));
    }
    let mut resumed_after = reopened(
        "kept-secret-after-rewind",
        vec![done("back")],
        &records(&h.store),
    );
    for agent in [&mut h, &mut resumed_before, &mut resumed_after] {
        agent.run(vec![steer("again")], 1).await;
        assert_eq!(request_letters(agent, &letter), 1);
        assert_eq!(
            box_letters(&records(&agent.store), "b"),
            [(letter.as_str(), false)]
        );
        assert_extends(&[prefix.clone(), agent.provider.texts().pop().unwrap()]);
    }
    stop_box_process(&mut h).await;
}

#[tokio::test]
async fn a_window_gone_with_nothing_open_emits_and_logs_nothing() {
    let mut h = asking("secret-no-op", vec![done("ok")]);
    h.run(vec![steer("go")], 1).await;
    let (events, mut shown) = mpsc::channel(16);
    let before = records(&h.store).len();
    h.agent.window_left(&events, Leaving::Closed).await;
    assert!(shown.try_recv().is_err());
    assert_eq!(records(&h.store).len(), before);
}

const KEPT: &str = "CANARY-kept-secret-value-0001";

fn bash_step(id: &str, command: &str) -> Step {
    uses(&[call(id, "bash", json!({"command": command}))])
}

#[tokio::test]
async fn a_kept_secret_reaches_only_commands_that_name_it() {
    if !have_bash() {
        return;
    }
    let keep =
        json!({"name": "DEPLOY_TOKEN", "command": "printf 'CANA''RY-kept-secret-value-0001\\n'"});
    let held = json!({"command": "printf 'job=<%s>' \"$DEPLOY_TOKEN\"", "run_in_background": true, "keep_running": true});
    let mut h = jobs(
        "kept-secret-named",
        vec![
            uses(&[call("a", "keep_secret", keep)]),
            bash_step(
                "b",
                "printf 'got=<%s> len=%s' \"$DEPLOY_TOKEN\" \"$(printf %s \"$DEPLOY_TOKEN\" | wc -c)\"",
            ),
            bash_step(
                "c",
                "printenv DEPLOY_TOKEN || echo none; echo old=$DEPLOY_TOKEN_OLD",
            ),
            bash_step("d", "printf 'braced=<%s>' \"${DEPLOY_TOKEN:?}\""),
            uses(&[call("e", "bash", held)]),
            done("thanks"),
        ],
        false,
    );
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    assert!(tool_text(&h, "a").contains("Kept DEPLOY_TOKEN; write $DEPLOY_TOKEN"));
    let named = tool_text(&h, "b");
    assert!(named.contains("got=<[redacted]>"), "{named}");
    assert!(named.contains(&format!("len={}", KEPT.len())), "{named}");
    let unnamed = tool_text(&h, "c");
    assert!(
        unnamed.contains("none") && unnamed.contains("old="),
        "{unnamed}"
    );
    assert!(tool_text(&h, "d").contains("braced=<[redacted]>"));
    assert!(tool_text(&h, "e").contains("job=<>"));
    let every = format!("{events:?}{:?}{}", h.requests(), logged(&h));
    assert!(!every.contains("CANARY"));
    assert!(!files_hold(&h._env.root, "CANARY"));
}

const SEEN: &str = "CANARY-seen-secret-value-0001";
const SENT: &str = "CANARY-sent-by-command-value-0002";
const SPACED: &str = "CANARY spaced value 0003";
const QUOTED: &str = "CANARY-quote\"d-value-0004";
const TWENTY: &str = "CANARY-twenty-chars!";
const NEVER: &str = "CANARY-never-sent-value-0005";
const SAID: &str =
    "I kept CANARY-seen-secret-value-0001 and CANARY-sent-by-command-value-0002 as CANARY-sent…";
const MULLED: &str = "CANARY-signature-0006";
const SHORT: &str = "CANARYSHORT";
const PIN: &str = "CANARYPIN";
const PIN_WORD: &str = "myCANARYPINcode";
const WARNING: &str = "tell the user to replace it where it was issued";

fn prints(value: &str) -> String {
    let (head, tail) = value.split_at(4);
    format!("printf '%s' '{head}''{tail}'")
}

fn seen_records(h: &Harness) -> Vec<(usize, LogRecord)> {
    records(&h.store)
        .into_iter()
        .enumerate()
        .filter(|(_, r)| matches!(r.event, LogEvent::SecretSeen { .. }))
        .collect()
}

fn already_sent(events: &[AgentEvent], id: &str) -> bool {
    matches!(
        finished_call(events, id),
        AgentEvent::ToolCallFinished { facts, .. } if facts.iter().any(|f| matches!(f, Fact::AlreadySent { .. }))
    )
}

fn marking_plan(last: &'static str) -> Vec<Step> {
    let by_command = |id: &str, name: &str, value: &str| {
        uses(&[call(
            id,
            "keep_secret",
            json!({"name": name, "command": prints(value)}),
        )])
    };
    vec![
        bash_step("a", &prints(SEEN)),
        uses(&[call(
            "b",
            "keep_secret",
            json!({"name": "LEAKED_TOKEN", "starts_with": "CANA", "ends_with": "0001"}),
        )]),
        bash_step("c", &prints(SEEN)),
        bash_step("d", &prints(SENT)),
        by_command("e", "SENT_TOKEN", SENT),
        bash_step("f", &prints(SPACED)),
        by_command("g", "SPACE_TOKEN", SPACED),
        bash_step("h", &prints(QUOTED)),
        by_command("i", "QUOTE_TOKEN", QUOTED),
        bash_step("j", &prints(TWENTY)),
        by_command("k", "TWENTY_TOKEN", TWENTY),
        by_command("l", "NEVER_TOKEN", NEVER),
        bash_step("m", &prints(PIN_WORD)),
        by_command("n", "PIN_KEY", PIN),
        bash_step("o", &prints(SHORT)),
        by_command("p", "SHORT_KEY", SHORT),
        done(last),
    ]
}

#[tokio::test]
async fn a_seen_secret_is_hidden_from_then_on_with_a_warning() {
    if !have_bash() {
        return;
    }
    let mut h = jobs("seen-secret", marking_plan("thanks"), false);
    let events = h.drive(vec![steer("go")], nothing, turns(1), PATIENT).await;
    for id in ["b", "e", "g", "i", "k"] {
        assert!(already_sent(&events, id), "{id}: {events:#?}");
        assert!(tool_text(&h, id).contains(WARNING), "{id}");
    }
    assert!(!already_sent(&events, "l"), "{events:#?}");
    assert!(!already_sent(&events, "n"), "{events:#?}");
    assert!(already_sent(&events, "p"), "{events:#?}");
    assert!(!tool_text(&h, "n").contains(WARNING));
    assert!(!tool_text(&h, "l").contains(WARNING));
    assert!(tool_text(&h, "a").contains(SEEN));
    let hidden = tool_text(&h, "c");
    assert!(
        hidden.contains("[redacted]") && !hidden.contains(SEEN),
        "{hidden}"
    );
    let seen = seen_records(&h);
    let names: Vec<_> = seen
        .iter()
        .filter_map(|(_, r)| match &r.event {
            LogEvent::SecretSeen { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["LEAKED_TOKEN", "SENT_TOKEN"]);
    let all = records(&h.store);
    let expected = [("b", SEEN, ("CANA", "0001")), ("e", SENT, ("CANA", "0002"))];
    for ((at, record), (id, value, ends)) in seen.iter().zip(expected) {
        let LogEvent::SecretSeen {
            length,
            starts_with,
            ends_with,
            ..
        } = &record.event
        else {
            unreachable!()
        };
        assert_eq!(*length as usize, value.chars().count());
        assert_eq!((starts_with.as_str(), ends_with.as_str()), ends);
        assert!(!serde_json::to_string(record).unwrap().contains(value));
        let finished = all
            .iter()
            .position(
                |r| matches!(&r.event, LogEvent::ToolCallFinished { call_id, .. } if call_id == id),
            )
            .unwrap();
        assert!(*at < finished, "{id}");
    }
    for value in [SEEN, SENT, SPACED, QUOTED, TWENTY, NEVER] {
        assert_eq!(crate::session::held().mask(value), "[redacted]", "{value}");
    }
}

fn split_reply() -> Step {
    let cut = SAID.find(SEEN).unwrap() + 10;
    let thought = thinking(0, &format!("I weighed {SEEN}"), MULLED);
    let mut reply = script(&[], StopReason::EndTurn);
    let said = texts(1, &[&SAID[..cut], &SAID[cut..]]);
    reply.splice(2..2, thought.into_iter().chain(said));
    Step::from(reply)
}

fn history_of(records: &[LogRecord]) -> Vec<Message> {
    rebuild_history(records.iter().map(|r| &r.event), no_images)
        .unwrap()
        .messages
}

#[tokio::test]
async fn a_resumed_chat_hides_a_marked_secret_and_sends_the_same_request() {
    if !have_bash() {
        return;
    }
    let mut plan = marking_plan(SAID);
    plan.pop();
    plan.push(split_reply());
    let mut h = jobs("resumed-marked", plan, false);
    let opening = ClientCommand::send(
        "opening",
        format!("my token is {SEEN} and {SENT}; I wrote CANARY-seen… for short"),
    );
    let live = h.drive(vec![opening], nothing, turns(1), PATIENT).await;
    let live_text = |thought: bool| -> String {
        live.iter()
            .filter_map(|event| match event {
                AgentEvent::TextDelta { text, .. } if !thought => Some(text.as_str()),
                AgentEvent::ThinkingDelta { text, .. } if thought => Some(text.as_str()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        live_text(false),
        "I kept [redacted] and [redacted] as CANARY-sent…"
    );
    assert_eq!(live_text(true), "I weighed [redacted]");
    let written = records(&h.store);
    let toolbox = job_tools();
    let replay = |records: &[LogRecord]| {
        let recovered =
            crate::resume::recover(crate::session::reread(records).unwrap(), &h.store, &|_| {
                None
            })
            .unwrap();
        let events = crate::resume::transcript(&recovered.records, &toolbox, None);
        (recovered.records, format!("{events:?}"))
    };
    let bytes = |messages: &[Message]| serde_json::to_string(messages).unwrap();
    let rebuilt = history_of(&written);
    assert_eq!(bytes(&rebuilt), bytes(&h.agent.history()));
    crate::session::reset_held_for_test();
    let (kept, shown) = replay(&written);
    assert!(!shown.contains(SEEN) && !shown.contains(SENT), "{shown}");
    assert!(shown.contains("[redacted]"));
    assert!(shown.contains("my token is [redacted]"), "{shown}");
    assert!(
        shown.contains("I kept [redacted] and [redacted]"),
        "{shown}"
    );
    assert_eq!(bytes(&history_of(&kept)), bytes(&rebuilt));
    assert!(bytes(&rebuilt).contains(SEEN));
    assert!(bytes(&rebuilt).contains(&format!("I weighed {SEEN}")));
    assert!(bytes(&rebuilt).contains(MULLED));
    let sent = h.provider.sent();
    let last = sent.last().unwrap();
    let shared = last.messages.len() - 1;
    assert_eq!(
        bytes(&history_of(&kept)[..shared]),
        bytes(&last.messages[..shared])
    );

    crate::session::reset_held_for_test();
    let at = written
        .iter()
        .position(
            |r| matches!(&r.event, LogEvent::SecretSeen { name, .. } if name == "LEAKED_TOKEN"),
        )
        .unwrap();
    let (_, shown) = replay(&written[..=at]);
    assert!(!shown.contains(SEEN), "{shown}");
    assert_eq!(crate::session::held().mask(SEEN), "[redacted]");
    assert_eq!(crate::session::held().mask(SENT), SENT);
}

fn open_lines(h: &Harness) -> usize {
    let last = h.provider.texts().pop().unwrap();
    last.matches("Still open on the user's screen").count()
}

#[tokio::test]
async fn the_turn_opening_names_open_boxes_once_and_a_head_names_them_again() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let ask = |id: &str, input: Value| uses(&[call(id, "ask_user", input)]);
    let process = |id: &str, input: Value| uses(&[call(id, "process", input)]);
    let tools = job_tools().with_entries([crate::tool::testkit::ask_user()]);
    let mut h = jobs_with(
        "open-line",
        vec![
            background_terminal(PROMPT),
            ask("q", crate::agent::tests::question()),
            done("asked"),
            asked("b", 0),
            done("boxed"),
            done("same"),
            withdraw("w"),
            process("t", json!({"id": 1, "ask_user_to_attach": "a login"})),
            done("attached"),
            done("quiet"),
            super::wakes::native_summary(),
            ask("wq", json!({"withdraw": true})),
            done("question gone"),
            process("wt", json!({"id": 1, "withdraw": true})),
            done("request gone"),
            done("all gone"),
        ],
        true,
        tools,
        GRACE,
    );
    h.agent = crate::plugin::testing::with_test_hooks(
        h.agent.with_user_input(true),
        vec![crate::tool::testkit::ask_user_source()],
    );
    let boxed = "the box asking for \\\"sudo password\\\" for process 1";
    let both = "your questions (Plan); your request that the user type into process 1";
    h.run(vec![steer("go")], 1).await;
    assert_eq!(open_lines(&h), 0);
    h.run(vec![steer("two")], 1).await;
    assert_eq!(open_lines(&h), 1);
    h.run(vec![steer("three")], 1).await;
    let said = h.provider.texts().pop().unwrap();
    assert_eq!(open_lines(&h), 2);
    assert_eq!(said.matches(boxed).count(), 1, "{said}");
    h.run(vec![steer("four")], 1).await;
    assert_eq!(open_lines(&h), 2);
    h.run(vec![steer("five")], 1).await;
    let said = h.provider.texts().pop().unwrap();
    assert_eq!(open_lines(&h), 3);
    assert_eq!(said.matches(both).count(), 1, "{said}");
    assert_extends(&h.provider.texts());
    h.idle(vec![ClientCommand::Compact {
        focus: None,
        request: RequestId(1),
    }])
    .await;
    h.run(vec![steer("six")], 1).await;
    let said = h.provider.texts().pop().unwrap();
    assert_eq!(open_lines(&h), 1);
    assert_eq!(said.matches(both).count(), 1, "{said}");
    h.run(vec![steer("seven")], 1).await;
    let said = h.provider.texts().pop().unwrap();
    assert_eq!(open_lines(&h), 2);
    assert!(
        said.contains(
            "Still open on the user's screen: your request that the user type into process 1."
        ),
        "{said}"
    );
    h.run(vec![steer("eight")], 1).await;
    let said = h.provider.texts().pop().unwrap();
    let nothing = "Nothing you asked the user is open on their screen any more.";
    assert_eq!(said.matches(nothing).count(), 1, "{said}");
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}
