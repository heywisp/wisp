use std::fs;
use std::path::Path;

use wisp_protocol::log::{LogRecord, no_images, rebuild_history};
use wisp_protocol::{AgentPath, Ends, Fact, KEY_MAX, MailId, MailKind, Secret, SecretRequestEnd};

use super::attaching::{asking, background_terminal, logged, tool_text};
use super::*;
use crate::agent::Mail;
use crate::agent::question::ASK_LIMIT;
use crate::agent::testing::{script, texts, thinking};
use crate::agent::view::Leaving;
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

fn closed(events: &[AgentEvent], how: SecretRequestEnd) -> usize {
    position(
        events,
        |e| matches!(e, AgentEvent::SecretRequestClosed { call_id, how: h } if call_id == "b" && *h == how),
    )
}

fn finished(events: &[AgentEvent]) -> usize {
    position(
        events,
        |e| matches!(e, AgentEvent::ToolCallFinished { call_id, .. } if call_id == "b"),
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
        vec![background_terminal(PROMPT), asked("b", 8), done("thanks")],
    );
    let react = entering(vec![answer("b", SECRET)]);
    let events = h.drive(vec![steer("go")], react, turns(1), PATIENT).await;
    let requested = position(&events, |e| {
        matches!(
            e,
            AgentEvent::SecretRequested { call_id, id: Some(1), destination: None, asked_by: None, name, reason, show }
                if call_id == "b" && name == "sudo password" && reason == "To run apt."
                    && *show == Ends { start: 8, end: 4 }
        )
    });
    let entered = closed(&events, SecretRequestEnd::Entered);
    assert!(
        requested < entered && entered < finished(&events),
        "{events:#?}"
    );
    let later = h.idle(Vec::new()).await;
    let typed = |e: &&AgentEvent| matches!(e, AgentEvent::ProcessOutput { text, .. } if text.contains("got-19"));
    assert!(events.iter().chain(&later).any(|e| typed(&e)), "{later:#?}");
    let events = [events, later].concat();
    let last = tool_text(&h, "b");
    assert!(
        last.contains("typed it into process 1, then pressed Enter"),
        "{last}"
    );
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
    assert!(!files_hold(&h._env.root, "CANARY"));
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
    let events = h.drive(vec![steer("go")], react, turns(1), PATIENT).await;
    closed(&events, SecretRequestEnd::Entered);
    let result = tool_text(&h, "c");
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
            uses(&[call("d", "bash", json!({"command": "printf CANARYabc"}))]),
            done("thanks"),
        ],
    );
    let events = h
        .drive(
            vec![steer("go")],
            entering(vec![answer("b", secret)]),
            turns(1),
            PATIENT,
        )
        .await;
    closed(&events, SecretRequestEnd::Entered);
    let result = tool_text(&h, "c");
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
        vec![background_terminal(ONE_LINE), asked("b", 0), done("thanks")],
    );
    let two_lines = format!("{SECRET}\nsecond");
    let react = entering(vec![
        answer("nope", SECRET),
        answer("b", &two_lines),
        answer("b", &"x".repeat(KEY_MAX + 1)),
        answer("b", "bell\u{7}CANARY"),
        answer("b", &format!("{SECRET}\n")),
    ]);
    let events = h.drive(vec![steer("go")], react, turns(1), PATIENT).await;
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
    assert!(
        tool_text(&h, "b").contains("typed it into process 1"),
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
    assert!(
        closed(&events, SecretRequestEnd::Stopped) < finished(&events),
        "{events:#?}"
    );
    assert_eq!(terminal(&events), 1, "{events:#?}");
    stopped
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let ending = "printf 'Password: '; stty -echo; exec sleep 2";
    let mut ended = asking(
        "secret-ended",
        vec![background_terminal(ending), asked("b", 0), done("ok")],
    );
    let events = ended
        .drive(vec![steer("go")], nothing, turns(1), PATIENT)
        .await;
    assert!(
        closed(&events, SecretRequestEnd::ProcessEnded) < finished(&events),
        "{events:#?}"
    );
    let said = tool_text(&ended, "b");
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

const NOT_ENTERED: &str = "Not entered: nobody entered the secret";

async fn unanswered(
    name: &str,
    react: impl FnMut(&AgentEvent) -> Vec<ClientCommand>,
    quiet: Duration,
) -> Harness {
    let mut h = asking(
        name,
        vec![background_terminal(PROMPT), asked("b", 0), done("ok")],
    );
    let events = h.drive(vec![steer("go")], react, turns(1), quiet).await;
    assert!(
        closed(&events, SecretRequestEnd::Stopped) < finished(&events),
        "{events:#?}"
    );
    let said = tool_text(&h, "b");
    assert!(said.contains(NOT_ENTERED), "{said}");
    h
}

#[tokio::test]
async fn a_message_or_a_report_or_a_lost_window_ends_a_secret_box() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let mut steered = unanswered("secret-steered", entering(vec![steer("hurry")]), PATIENT).await;
    let last = format!("{:?}", steered.requests().last());
    assert!(last.contains("hurry"), "{last}");
    steered
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let mut reported = asking(
        "secret-reported",
        vec![background_terminal(PROMPT), asked("b", 0), done("ok")],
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
                text: "the build finished".into(),
                checklist_spans: Vec::new(),
            };
            mail.send(report).unwrap();
        }
        Vec::new()
    };
    let events = reported
        .drive(vec![steer("go")], react, turns(1), PATIENT)
        .await;
    assert!(
        closed(&events, SecretRequestEnd::Stopped) < finished(&events),
        "{events:#?}"
    );
    let last = format!("{:?}", reported.requests().last());
    assert!(last.contains("the build finished"), "{last}");
    reported
        .idle(vec![ClientCommand::StopProcess { id: 1 }])
        .await;
    let mut gone = unanswered(
        "secret-window-gone",
        entering(vec![ClientCommand::WindowGone]),
        PATIENT,
    )
    .await;
    gone.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_secret_box_closes_at_the_time_limit() {
    if !has_ctty() {
        return;
    }
    let _serial = crate::jobs::exec::pty::TERMINAL_TESTS.lock().await;
    let start = tokio::time::Instant::now();
    let mut h = unanswered("secret-time", nothing, ASK_LIMIT * 2).await;
    assert!(start.elapsed() >= ASK_LIMIT, "{:?}", start.elapsed());
    h.idle(vec![ClientCommand::StopProcess { id: 1 }]).await;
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
