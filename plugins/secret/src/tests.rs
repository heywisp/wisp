use futures::executor::block_on;
use wisp_plugin_api::host::SecretRefusal;
use wisp_plugin_api::kept_secrets::{
    KeepCommand, KeepEnd, KeepRefusal, KeepSource, Kept, Ran, SeenEnds,
};
use wisp_plugin_api::manifest::{Capability, Manifest, Origin, Platform};
use wisp_plugin_api::questions::{OpenBox, SecretOpen, Withdrawn};
use wisp_plugin_api::types::{Completed, ExitStatus, Fact};
use wisp_plugin_testkit::host::{FakeCall, FakeHost};
use wisp_tool_text::question::SECRET_CAPABILITY;

use super::*;

fn input() -> Value {
    json!({
        "process": 4,
        "name": "deploy token",
        "reason": "To add it to Wisp as the account work.",
        "end_input": true,
        "show_start": 8,
        "show_end": 4
    })
}

fn plugin(posted: SecretPosted) -> (AskSecret, wisp_plugin_testkit::host::SecretCalls) {
    let host = FakeHost {
        secret_posted: Some(posted),
        ..FakeHost::default()
    };
    let asked = host.secret_asked.clone();
    (AskSecret::new(Arc::new(host)), asked)
}

fn refusal(input: &Value) -> Option<String> {
    block_on(
        plugin(SecretPosted::Open)
            .0
            .prepare(NAME, &input.to_string()),
    )
    .err()
}

#[test]
fn the_manifest_names_match_the_shared_constants() {
    let manifest = Manifest::parse(MANIFEST, Origin::Bundled).unwrap();
    assert_eq!(manifest.id, "secret");
    assert_eq!(manifest.world, "0.4.0");
    let [ask, keep] = manifest.tools.as_slice() else {
        panic!("{:?}", manifest.tools)
    };
    assert_eq!(ask.name, SECRET_TOOL);
    assert_eq!(ask.provides, [SECRET_CAPABILITY]);
    assert_eq!(ask.platforms, [Platform::Unix]);
    assert_eq!(keep.name, keep::NAME);
    assert!(keep.provides.is_empty());
    assert_eq!(keep.platforms, [Platform::Unix]);
    let [section] = manifest.prompt_sections.as_slice() else {
        panic!("{:?}", manifest.prompt_sections)
    };
    assert_eq!(section.name, SECTION);
    assert_eq!(manifest.capabilities.requested, [Capability::Ask]);
}

#[test]
fn the_metadata_asks_the_user_ends_the_reply_and_has_no_time_limit() {
    let meta = meta();
    assert!(meta.asks_user && meta.ends_reply);
    assert!(!meta.parallel_safe && !meta.saves_output && !meta.reports_jobs);
    assert_eq!(meta.timeouts.max_ms, None);
    assert_eq!(
        block_on(plugin(SecretPosted::Open).0.time_limit_ms(NAME, "{}")),
        None
    );
    assert_eq!(meta.writing.as_deref(), Some("a secret request"));
}

#[test]
fn the_tool_has_no_field_for_the_value_and_the_show_limit_is_one_constant() {
    let schema = schema();
    let properties = schema["properties"].as_object().unwrap();
    let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
    names.sort_unstable();
    let mut fields = FIELDS.to_vec();
    fields.sort_unstable();
    assert_eq!(names, fields);
    assert_eq!(schema.get("required"), None);
    assert_eq!(schema["additionalProperties"], json!(false));
    for field in ["show_start", "show_end"] {
        assert_eq!(properties[field]["maximum"], json!(SHOW_MAX));
        assert_eq!(properties[field]["minimum"], json!(0));
    }
    assert_eq!(SHOW_MAX, 16);
    let canonical = def().kind;
    let ToolKind::Client(client) = canonical else {
        panic!("not a client tool")
    };
    assert!(!client.description.contains('/') && !client.description.contains("20"));
}

#[test]
fn a_call_is_parsed_into_the_ask_and_the_defaults_are_zero_and_false() {
    assert_eq!(
        parse(&input()),
        Ok(Call::Ask(SecretAsk {
            process: 4,
            name: "deploy token".into(),
            reason: "To add it to Wisp as the account work.".into(),
            end_input: true,
            show_start: 8,
            show_end: 4,
        }))
    );
    let bare = json!({"process": 1, "name": "sudo password", "reason": "To run apt."});
    let Ok(Call::Ask(parsed)) = parse(&bare) else {
        panic!("not an ask")
    };
    assert_eq!(
        (parsed.end_input, parsed.show_start, parsed.show_end),
        (false, 0, 0)
    );
    let edge = json!({"process": 1, "name": "n", "reason": "r", "show_start": 16, "show_end": 0});
    assert!(matches!(parse(&edge), Ok(Call::Ask(ask)) if ask.show_start == 16));
}

#[test]
fn withdraw_stands_alone_and_is_the_other_form_of_the_call() {
    assert_eq!(parse(&json!({"withdraw": true})), Ok(Call::Withdraw));
    let both = {
        let mut call = input();
        call["withdraw"] = json!(true);
        call
    };
    assert_eq!(
        refusal(&both),
        Some("give `withdraw` with no other field, or leave it out to ask".to_owned())
    );
    assert_eq!(
        refusal(&json!({"withdraw": false})),
        Some("`withdraw` must be true; leave it out to ask".to_owned())
    );
    assert!(refusal(&json!({})).is_some());
    let prepared = block_on(
        plugin(SecretPosted::Open)
            .0
            .prepare(NAME, &json!({"withdraw": true}).to_string()),
    );
    assert_eq!(
        prepared.unwrap().display(),
        withdraw_display(NAME, "the box")
    );
}

#[test]
fn a_bad_field_refuses_the_call_before_anyone_is_asked() {
    for field in ["show_start", "show_end"] {
        let sentence = format!("`{field}` must be a whole number from 0 to 16");
        for bad in [
            json!(4.5),
            json!(-1),
            json!(17),
            json!(256),
            json!("4"),
            json!(null),
            json!(true),
        ] {
            let mut call = input();
            call[field] = bad.clone();
            assert_eq!(refusal(&call), Some(sentence.clone()), "{field} {bad}");
        }
    }
    for (field, most) in [("name", NAME_CHARS), ("reason", REASON_CHARS)] {
        let sentence =
            format!("`{field}` must be one line of text, not empty, at most {most} characters");
        for bad in [
            json!("x".repeat(most + 1)),
            json!("two\nlines"),
            json!("bell\u{7}"),
            json!("  "),
            json!(""),
            json!(7),
        ] {
            let mut call = input();
            call[field] = bad.clone();
            assert_eq!(refusal(&call), Some(sentence.clone()), "{field} {bad}");
        }
    }
    for (field, bad) in [
        ("process", json!(0)),
        ("process", json!(-3)),
        ("process", json!("4")),
        ("process", json!(4_294_967_296_u64)),
        ("end_input", json!("yes")),
        ("secret", json!("CANARY-secret-0001")),
    ] {
        let mut call = input();
        call[field] = bad.clone();
        let said = refusal(&call).unwrap_or_default();
        assert!(!said.is_empty(), "{field} {bad}");
        assert!(!said.contains("CANARY"), "{said}");
    }
    let mut missing = input();
    missing.as_object_mut().unwrap().remove("reason");
    assert!(refusal(&missing).is_some());
    assert!(refusal(&json!([1])).is_some());
    assert_eq!(
        block_on(plugin(SecretPosted::Open).0.prepare(NAME, "{")).err(),
        Some("input is not JSON: EOF while parsing an object at line 1 column 1".to_owned())
    );
    let full_name = "n".repeat(NAME_CHARS);
    let mut longest = input();
    longest["name"] = json!(full_name);
    assert_eq!(refusal(&longest), None);
}

#[test]
fn the_row_asks_for_the_name_and_reads_asked_for_when_it_is_done() {
    let prepared = block_on(
        plugin(SecretPosted::Open)
            .0
            .prepare(NAME, &input().to_string()),
    );
    assert_eq!(
        prepared.unwrap().display(),
        Display {
            action: Action::Other("ask_secret".into()),
            verbs: Some(Verbs {
                doing: "Asking for".into(),
                done: "Asked for".into(),
                failed: "couldn't ask".into(),
            }),
            target: "deploy token".into(),
            output: OutputKind::None,
            view: None,
            title: None,
        }
    );
}

fn result_of(posted: SecretPosted, end_input: bool) -> ToolRun {
    let (plugin, _) = plugin(posted);
    let mut call = input();
    call["end_input"] = json!(end_input);
    call["process"] = json!(7);
    let prepared = block_on(plugin.prepare(NAME, &call.to_string())).unwrap();
    block_on(plugin.run(prepared, &FakeCall::default()))
}

#[test]
fn each_posting_has_its_own_sentence_and_outcome() {
    let failed = |sentence: &str| {
        (
            Outcome::Failed(Failure {
                message: sentence.to_owned(),
                before_start: false,
            }),
            sentence.to_owned(),
        )
    };
    let open = SecretOpen {
        name: "sudo password".to_owned(),
        process: 3,
    };
    let cases = [
        (
            SecretPosted::Unavailable,
            failed(&jobs::secret_unavailable()),
        ),
        (
            SecretPosted::Busy(Some(OpenBox::Secret(open))),
            failed(
                "Not asked: your box asking for \"sudo password\" for process 3 is still open. Withdraw it first (ask_secret with withdraw set to true), then ask again.",
            ),
        ),
        (
            SecretPosted::Busy(Some(OpenBox::Attach(4))),
            failed(
                "Not asked: your request that the user type into process 4 is still open. Withdraw it first (process with id 4 and withdraw set to true), then ask again.",
            ),
        ),
        (
            SecretPosted::Busy(None),
            failed(
                "Not asked: another box or request is open on the user's screen. Ask again once it closes.",
            ),
        ),
        (
            SecretPosted::Refused(SecretRefusal::NoProcess),
            failed(&format!("Not asked: {}.", jobs::no_process(7))),
        ),
        (
            SecretPosted::Refused(SecretRefusal::Ended),
            failed("Not asked: process 7 has ended."),
        ),
        (
            SecretPosted::Refused(SecretRefusal::ShowsInput),
            failed(
                "Not typed: process 7's terminal would show what is typed, so the secret would land in its output. If it hasn't reached its prompt yet, wait for the prompt and call again; otherwise start the command again without tty so that it reads the secret from standard input.",
            ),
        ),
        (
            SecretPosted::Refused(SecretRefusal::NoInput),
            failed(
                "Not asked: process 7 takes no input. Start the command with run_in_background, which keeps its standard input open, and call again.",
            ),
        ),
        (
            SecretPosted::Refused(SecretRefusal::Attached),
            failed("Not asked: the user is typing into process 7 themselves."),
        ),
        (
            SecretPosted::Refused(SecretRefusal::TooLong),
            failed(
                "Not typed: the secret is longer than one terminal line can take. Start the command again without tty so that it reads standard input.",
            ),
        ),
    ];
    for (posted, (outcome, sentence)) in cases {
        let run = result_of(posted.clone(), true);
        assert_eq!(run.outcome, outcome, "{posted:?}");
        assert_eq!(run.result.as_deref(), Some(sentence.as_str()), "{posted:?}");
        assert!(run.facts.is_empty(), "{posted:?}");
    }
}

#[test]
fn an_open_box_returns_at_once_and_says_when_the_secret_will_be_typed() {
    let enter = result_of(SecretPosted::Open, false);
    assert_eq!(
        enter.result.as_deref(),
        Some(
            "Asked. A box asking for \"deploy token\" is open on the user's screen. Once they enter it, Wisp types it into process 7, then presses Enter and a later message tells you, never with the secret. Until then, go on with any work that doesn't need it, and end your turn when nothing is left. The box closes by itself after 10 minutes. If you no longer need it, withdraw it: call ask_secret with withdraw set to true."
        )
    );
    let closed = result_of(SecretPosted::Open, true);
    assert!(closed.result.as_deref().is_some_and(|text| {
        text.contains("into process 7 and closes its input and a later message")
    }));
    let (plugin, _) = plugin(SecretPosted::Open);
    let input = input().to_string();
    let letter = |end| block_on(plugin.box_letter(NAME, &input, end));
    assert_eq!(
        letter(BoxEnd::Entered).as_deref(),
        Some(
            "The user entered the secret \"deploy token\" and Wisp typed it into process 4 and closed its input. You were not shown it; check the process to see whether it was accepted."
        )
    );
    for refusal in [None, Some(SecretRefusal::ShowsInput)] {
        assert_eq!(
            letter(BoxEnd::NotTyped(refusal)),
            Some(jobs::secret_not_typed(4, refusal))
        );
    }
    for run in [enter, closed] {
        assert!(run.facts.is_empty());
        assert_eq!(
            run.outcome,
            Outcome::Completed(wisp_plugin_api::types::Completed {
                is_error: false,
                exit: None,
            })
        );
    }
}

#[test]
fn the_host_is_asked_once_with_the_ask_as_the_model_gave_it() {
    let (plugin, asked) = plugin(SecretPosted::Open);
    let prepared = block_on(plugin.prepare(NAME, &input().to_string())).unwrap();
    let call = FakeCall {
        id: "toolu_07".into(),
        ..FakeCall::default()
    };
    block_on(plugin.run(prepared, &call));
    let asked = asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        [(
            "toolu_07".to_owned(),
            SecretAsk {
                process: 4,
                name: "deploy token".into(),
                reason: "To add it to Wisp as the account work.".into(),
                end_input: true,
                show_start: 8,
                show_end: 4,
            }
        )]
    );
}

#[test]
fn a_withdraw_asks_the_host_for_the_secret_box_and_says_whether_one_was_open() {
    for (reply, outcome, result) in [
        (
            Withdrawn::Done,
            Outcome::Completed(Completed {
                is_error: false,
                exit: None,
            }),
            jobs::SECRET_WITHDRAWN,
        ),
        (
            Withdrawn::NothingOpen,
            Outcome::Failed(Failure {
                message: jobs::SECRET_NOTHING_OPEN_MESSAGE.to_owned(),
                before_start: false,
            }),
            jobs::SECRET_NOTHING_OPEN,
        ),
    ] {
        let host = FakeHost {
            withdraw_reply: reply,
            ..FakeHost::default()
        };
        let seen = host.withdraw_calls.clone();
        let plugin = AskSecret::new(Arc::new(host));
        let prepared =
            block_on(plugin.prepare(NAME, &json!({"withdraw": true}).to_string())).unwrap();
        let call = FakeCall {
            id: "toolu_08".into(),
            ..FakeCall::default()
        };
        let run = block_on(plugin.run(prepared, &call));
        assert_eq!(run.outcome, outcome);
        assert_eq!(run.result.as_deref(), Some(result));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [("toolu_08".to_owned(), Prompt::Secret, None)]
        );
    }
}

fn keeper(end: KeepEnd, names: &[&str]) -> (AskSecret, wisp_plugin_testkit::host::KeepCalls) {
    let host = FakeHost {
        kept_end: Some(end),
        kept_names: names.iter().map(|name| (*name).to_owned()).collect(),
        programs: vec![("bash".to_owned(), "/usr/bin/bash".to_owned())],
        ..FakeHost::default()
    };
    let asked = host.kept_asked.clone();
    (AskSecret::new(Arc::new(host)), asked)
}

fn keep_input() -> Value {
    json!({"name": "DEPLOY_TOKEN", "command": "my-vault get deploy-token"})
}

fn kept(end: KeepEnd) -> ToolRun {
    let (plugin, _) = keeper(end, &[]);
    let prepared = block_on(plugin.prepare(keep::NAME, &keep_input().to_string())).unwrap();
    block_on(plugin.run(prepared, &FakeCall::default()))
}

#[test]
fn every_keep_end_has_its_sentence_and_no_failure_sets_an_exit_code() {
    let kept_line =
        "Kept DEPLOY_TOKEN; write $DEPLOY_TOKEN in the commands that need it and never print it.";
    let refused = |refusal: KeepRefusal| KeepEnd::Refused(refusal);
    let cases = [
        (
            KeepEnd::Kept(Kept {
                hidden: true,
                already_sent: false,
            }),
            kept_line.to_owned(),
        ),
        (
            KeepEnd::Kept(Kept {
                hidden: false,
                already_sent: false,
            }),
            format!("{kept_line} It is too short for Wisp to hide in what a command prints, so anything that prints it shows it."),
        ),
        (
            refused(KeepRefusal::BadName),
            format!(
                "Not kept: that isn't a name a secret can have. Use {}, such as DEPLOY_TOKEN.",
                keep::NAME_RULE
            ),
        ),
        (
            refused(KeepRefusal::NotText),
            "Not kept: the command printed something that isn't text. Make it print only the secret.".to_owned(),
        ),
        (
            refused(KeepRefusal::Empty),
            "Not kept: the command printed nothing.".to_owned(),
        ),
        (
            refused(KeepRefusal::TooLong),
            "Not kept: the command printed more than any secret holds. Make it print only the secret.".to_owned(),
        ),
        (
            refused(KeepRefusal::ManyLines),
            "Not kept: the command printed more than one line. Make it print only the secret, on one line.".to_owned(),
        ),
        (
            refused(KeepRefusal::Control),
            "Not kept: the command printed a control character, so it isn't a plain secret.".to_owned(),
        ),
        (
            refused(KeepRefusal::NotSeen),
            "Not kept: nothing sent in this chat starts and ends with those characters. The secret may already be hidden, or older than the chat's last summary; if a program on this computer can print it, keep it with that command instead.".to_owned(),
        ),
        (
            refused(KeepRefusal::SeveralSeen),
            "Not kept: more than one value sent in this chat starts and ends with those characters. Give longer starts_with and ends_with.".to_owned(),
        ),
        (
            KeepEnd::Exited(Ran {
                exit: ExitStatus::Code(1),
                errors: "vault is locked".to_owned(),
            }),
            "Not kept: the command exited with code 1. Its error message, with any secret blanked out:\nvault is locked".to_owned(),
        ),
        (
            KeepEnd::Exited(Ran {
                exit: ExitStatus::Signal(9),
                errors: String::new(),
            }),
            "Not kept: the command was ended by signal 9. It printed no error message.".to_owned(),
        ),
        (
            KeepEnd::Failed("No such file or directory".to_owned()),
            "Not kept: the command couldn't be run: No such file or directory".to_owned(),
        ),
        (
            KeepEnd::Unavailable,
            "Not kept: no secret can be kept in this session.".to_owned(),
        ),
    ];
    for (end, sentence) in cases {
        let run = kept(end.clone());
        let succeeded = matches!(end, KeepEnd::Kept(_));
        assert_eq!(
            run.outcome,
            Outcome::Completed(Completed {
                is_error: !succeeded,
                exit: None
            }),
            "{end:?}"
        );
        assert_eq!(run.result.as_deref(), Some(sentence.as_str()), "{end:?}");
        assert!(run.facts.is_empty(), "{end:?}");
    }
    let stopped = kept(KeepEnd::Stopped);
    assert_eq!(stopped.outcome, Outcome::Cancelled);
    assert_eq!(
        stopped.result.as_deref(),
        Some("Not kept: the lookup was stopped before it finished.")
    );
}

#[test]
fn the_host_is_asked_once_to_keep_the_name_by_bash_running_the_command() {
    let (plugin, asked) = keeper(
        KeepEnd::Kept(Kept {
            hidden: true,
            already_sent: false,
        }),
        &[],
    );
    let prepared = block_on(plugin.prepare(keep::NAME, &keep_input().to_string())).unwrap();
    block_on(plugin.run(prepared, &FakeCall::default()));
    assert_eq!(
        asked.lock().unwrap().clone(),
        [(
            "DEPLOY_TOKEN".to_owned(),
            KeepSource::Command(KeepCommand {
                program: "/usr/bin/bash".to_owned(),
                args: ["--noprofile", "--norc", "-c", "my-vault get deploy-token"]
                    .map(str::to_owned)
                    .to_vec(),
            })
        )]
    );
    let none = FakeHost::default();
    let lone = AskSecret::new(Arc::new(none));
    let prepared = block_on(lone.prepare(keep::NAME, &keep_input().to_string())).unwrap();
    let run = block_on(lone.run(prepared, &FakeCall::default()));
    assert_eq!(
        run.result.as_deref(),
        Some("Not kept: the command couldn't be run: bash wasn't found on this computer")
    );
}

#[test]
fn the_keep_row_has_verbs_no_title_and_the_name_and_command_as_its_target() {
    let (plugin, _) = keeper(KeepEnd::Unavailable, &[]);
    let verbs = Some(Verbs {
        doing: "Keeping secret".into(),
        done: "Kept secret".into(),
        failed: "couldn't keep".into(),
    });
    let shown = |target: &str| Display {
        action: Action::Other("keep_secret".into()),
        verbs: verbs.clone(),
        target: target.to_owned(),
        output: OutputKind::None,
        view: None,
        title: None,
    };
    let prepared = block_on(plugin.prepare(keep::NAME, &keep_input().to_string())).unwrap();
    assert_eq!(
        prepared.display(),
        shown("DEPLOY_TOKEN  my-vault get deploy-token")
    );
    let rejected = |input: Value| block_on(plugin.rejected_display(keep::NAME, &input.to_string()));
    assert_eq!(
        rejected(json!({"name": "PATH", "command": "my-vault get deploy-token", "x": 1})),
        Some(shown("PATH  my-vault get deploy-token"))
    );
    assert_eq!(rejected(json!({"name": "PATH"})), Some(shown("PATH")));
    assert_eq!(
        rejected(json!({"name": "PATH", "command": " "})),
        Some(shown("PATH"))
    );
    assert_eq!(
        rejected(json!({"name": "PATH", "command": "\n  my-vault get x\nmore"})),
        Some(shown("PATH  my-vault get x"))
    );
    assert_eq!(rejected(json!([1])), Some(shown("")));
    assert_eq!(block_on(plugin.rejected_display(NAME, "{}")), None);
}

#[test]
fn a_keep_call_with_a_bad_field_is_refused_before_anything_runs() {
    let (plugin, asked) = keeper(KeepEnd::Unavailable, &[]);
    for (input, said) in [
        (json!({"command": "x"}), "`name` must be text, not empty"),
        (
            json!({"name": "A_KEY", "command": " "}),
            "`command` must be text, not empty",
        ),
        (
            json!({"name": 4, "command": "x"}),
            "`name` must be text, not empty",
        ),
        (
            json!({"name": "A_KEY", "command": "x", "value": "CANARY"}),
            "unknown field `value`",
        ),
        (json!([]), "input must be an object"),
    ] {
        let refused = block_on(plugin.prepare(keep::NAME, &input.to_string())).err();
        assert_eq!(refused.as_deref(), Some(said), "{input}");
    }
    assert!(asked.lock().unwrap().is_empty());
    assert_eq!(
        block_on(plugin.time_limit_ms(keep::NAME, "{}")),
        Some(120_000)
    );
    assert_eq!(block_on(plugin.time_limit_ms(NAME, "{}")), None);
    let meta = keep::meta();
    assert!(meta.needs_workspace && !meta.asks_user && !meta.parallel_safe && !meta.saves_output);
}

fn seen_input() -> Value {
    json!({"name": "LEAKED_TOKEN", "starts_with": "CANA", "ends_with": "RY01"})
}

#[test]
fn the_seen_form_takes_two_bounded_ends_and_its_row_is_the_name_alone() {
    let schema = keep::schema();
    for field in ["starts_with", "ends_with"] {
        assert_eq!(schema["properties"][field]["minLength"], keep::ENDS_MIN);
        assert_eq!(schema["properties"][field]["maxLength"], keep::ENDS_MAX);
    }
    assert_eq!(schema["required"], json!(["name"]));
    let (plugin, asked) = keeper(KeepEnd::Unavailable, &[]);
    let long = "x".repeat(keep::ENDS_MAX + 1);
    let short = "x".repeat(keep::ENDS_MIN - 1);
    for (input, said) in [
        (
            json!({"name": "A_KEY", "starts_with": short, "ends_with": "RY01"}),
            "`starts_with` must be 4 to 16 characters with no spaces",
        ),
        (
            json!({"name": "A_KEY", "starts_with": "CANA", "ends_with": long}),
            "`ends_with` must be 4 to 16 characters with no spaces",
        ),
        (
            json!({"name": "A_KEY", "starts_with": "CA NA", "ends_with": "RY01"}),
            "`starts_with` must be 4 to 16 characters with no spaces",
        ),
        (
            json!({"name": "A_KEY", "starts_with": "CANA"}),
            "`ends_with` must be 4 to 16 characters with no spaces",
        ),
        (
            json!({"name": "A_KEY"}),
            "give `command`, or `starts_with` and `ends_with`",
        ),
        (
            json!({"name": "A_KEY", "command": "x", "starts_with": "CANA", "ends_with": "RY01"}),
            "give `command`, or `starts_with` and `ends_with`",
        ),
    ] {
        let refused = block_on(plugin.prepare(keep::NAME, &input.to_string())).err();
        assert_eq!(refused.as_deref(), Some(said), "{input}");
    }
    assert!(asked.lock().unwrap().is_empty());
    let prepared = block_on(plugin.prepare(keep::NAME, &seen_input().to_string())).unwrap();
    let display = prepared.display();
    assert_eq!(display.target, "LEAKED_TOKEN");
    assert_eq!(
        display.verbs.map(|verbs| verbs.done),
        Some("Kept secret".to_owned())
    );
}

#[test]
fn a_seen_keep_asks_the_host_with_the_ends_and_warns_when_the_value_was_sent() {
    let sent = KeepEnd::Kept(Kept {
        hidden: true,
        already_sent: true,
    });
    let (plugin, asked) = keeper(sent, &[]);
    let prepared = block_on(plugin.prepare(keep::NAME, &seen_input().to_string())).unwrap();
    let run = block_on(plugin.run(prepared, &FakeCall::default()));
    assert_eq!(
        asked.lock().unwrap().clone(),
        [(
            "LEAKED_TOKEN".to_owned(),
            KeepSource::Seen(SeenEnds {
                starts_with: "CANA".to_owned(),
                ends_with: "RY01".to_owned(),
            })
        )]
    );
    assert_eq!(
        run.outcome,
        Outcome::Completed(Completed {
            is_error: false,
            exit: None
        })
    );
    assert_eq!(run.facts, [Fact::AlreadySent("LEAKED_TOKEN".to_owned())]);
    let said = run.result.unwrap();
    assert!(
        said.starts_with("Kept LEAKED_TOKEN; write $LEAKED_TOKEN"),
        "{said}"
    );
    assert!(
        said.ends_with("tell the user to replace it where it was issued; if another agent started you, tell it in your report."),
        "{said}"
    );
    let plain = kept(KeepEnd::Kept(Kept {
        hidden: true,
        already_sent: false,
    }));
    assert!(plain.facts.is_empty());
}

#[test]
fn the_section_names_what_was_added_and_what_is_gone_and_is_silent_when_nothing_is_kept() {
    let render = |names: &[&str], previous: Prior, at: At| {
        let (plugin, _) = keeper(KeepEnd::Unavailable, names);
        block_on(plugin.render_section(SECTION, at, previous, None))
    };
    let list = "Kept secrets, set in each command that writes $NAME: API_TOKEN, DEPLOY_TOKEN.";
    let first = render(&["API_TOKEN", "DEPLOY_TOKEN"], Prior::None, At::Turn);
    assert_eq!(first.snapshot, "API_TOKEN,DEPLOY_TOKEN");
    assert_eq!(first.text.as_deref(), Some(list));
    let same = render(
        &["DEPLOY_TOKEN", "API_TOKEN"],
        Prior::Snapshot(first.snapshot.clone()),
        At::Turn,
    );
    assert_eq!(
        (same.snapshot.as_str(), same.text),
        (first.snapshot.as_str(), None)
    );
    let more = render(
        &["DEPLOY_TOKEN", "API_TOKEN"],
        Prior::Snapshot("DEPLOY_TOKEN".to_owned()),
        At::Turn,
    );
    assert_eq!(more.text.as_deref(), Some(list));
    let gone = render(&[], Prior::Snapshot("DEPLOY_TOKEN".to_owned()), At::Turn);
    assert_eq!(gone.snapshot, "");
    assert_eq!(
        gone.text.as_deref(),
        Some(
            "Kept secrets gone since Wisp restarted: DEPLOY_TOKEN. Keep them again with keep_secret, or ask the agent that kept them, before a command needs them."
        )
    );
    let some = render(
        &["API_TOKEN"],
        Prior::Snapshot("API_TOKEN,DEPLOY_TOKEN".to_owned()),
        At::Turn,
    );
    assert_eq!(
        some.text.as_deref(),
        Some(
            "Kept secrets gone since Wisp restarted: DEPLOY_TOKEN. Keep them again with keep_secret, or ask the agent that kept them, before a command needs them. Kept secrets, set in each command that writes $NAME: API_TOKEN."
        )
    );
    let head = render(&["DEPLOY_TOKEN", "API_TOKEN"], Prior::None, At::Head);
    assert_eq!(head.text.as_deref(), Some(list));
    for (previous, at) in [
        (Prior::None, At::Turn),
        (Prior::None, At::Head),
        (Prior::Snapshot(String::new()), At::Turn),
    ] {
        let nothing = render(&[], previous, at);
        assert_eq!((nothing.snapshot.as_str(), nothing.text), ("", None));
    }
    let (plugin, _) = keeper(KeepEnd::Unavailable, &["A_KEY"]);
    let other = block_on(plugin.render_section("other", At::Turn, Prior::None, None));
    assert_eq!(other, Rendered::default());
}
