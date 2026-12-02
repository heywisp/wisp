use wisp_plugin_api::host::{JobEnd, LostReason, StoppedBy};
use wisp_plugin_api::prompt::EndedJob;
use wisp_plugin_api::questions::SecretOpen;
use wisp_plugin_api::types::ExitStatus;

use super::*;

#[test]
fn a_missing_process_names_its_id() {
    assert_eq!(no_process(9), "there is no process 9");
    assert_eq!(no_process(0), "there is no process 0");
    assert_eq!(no_process(-2), "there is no process -2");
}

#[test]
fn each_end_has_its_sentence_and_its_words() {
    let table = [
        (
            JobEnd::Exited(ExitStatus::Code(2)),
            "Process 4 exited with code 2.",
            "exited with code 2",
        ),
        (
            JobEnd::Exited(ExitStatus::Signal(9)),
            "Process 4 was ended by signal 9.",
            "ended by signal 9",
        ),
        (
            JobEnd::Stopped(StoppedBy::Model),
            "Process 4 was stopped.",
            "stopped",
        ),
        (
            JobEnd::Stopped(StoppedBy::User),
            "Process 4 was stopped by the user.",
            "stopped by the user",
        ),
        (
            JobEnd::Stopped(StoppedBy::SessionEnded),
            "Process 4 was stopped when the session ended.",
            "stopped at the session's end",
        ),
        (
            JobEnd::Stopped(StoppedBy::TimeLimit(1500)),
            "Process 4 was stopped at its 1,500 ms time limit.",
            "stopped at its 1,500 ms limit",
        ),
        (
            JobEnd::Lost(LostReason::Gone),
            "Process 4 ended when Wisp restarted.",
            "ended when Wisp restarted",
        ),
        (
            JobEnd::Failed("no such file".into()),
            "Process 4 failed: no such file.",
            "failed",
        ),
    ];
    for (end, sentence, words) in table {
        assert_eq!(ended_sentence(4, &end), sentence);
        assert_eq!(state_sentence(4, Some(&end)), sentence);
        assert_eq!(state_words(Some(&end)), words);
        assert_eq!(state_words_for(Some(&end), true), words);
    }
    assert_eq!(state_sentence(4, None), "Process 4 is running.");
    assert_eq!(state_words(None), "running");
    assert_eq!(state_words_for(None, true), "running in a terminal");
    assert_eq!(state_words_for(None, false), "running");
}

#[test]
fn an_end_line_names_the_target_cut_and_counts_unread_lines() {
    let end = JobEnd::Exited(ExitStatus::Code(0));
    assert_eq!(
        end_line(3, "make test", &end, 0),
        "Process 3 (make test) exited with code 0."
    );
    assert_eq!(
        end_line(3, "make test", &end, 1_200),
        "Process 3 (make test) exited with code 0; 1,200 lines you haven't read."
    );
    let long = "x".repeat(80);
    let line = end_line(3, &long, &end, 1);
    assert!(
        line.starts_with(&format!("Process 3 ({}…)", "x".repeat(59))),
        "{line}"
    );
    assert!(line.ends_with("; 1 line you haven't read."), "{line}");
}

#[test]
fn a_typed_line_names_its_process() {
    assert_eq!(
        typed_line(7),
        "You typed into process 7 (the user attached to it)."
    );
}

#[test]
fn an_end_before_the_restart_names_its_command_and_the_restart() {
    let lost = |id, target: Option<&str>, end| {
        lost_line(&LostJob {
            id,
            target: target.map(str::to_owned),
            end,
        })
    };
    assert_eq!(
        lost(4, Some("cargo test"), JobEnd::Exited(ExitStatus::Code(1))),
        "Process 4 (cargo test) exited with code 1 before Wisp restarted."
    );
    assert_eq!(
        lost(2, None, JobEnd::Stopped(StoppedBy::Model)),
        "Process 2 was stopped before Wisp restarted."
    );
    assert_eq!(
        lost(3, Some("make"), JobEnd::Failed("no such file.".into())),
        "Process 3 (make) failed before Wisp restarted: no such file."
    );
    assert_eq!(
        lost(5, Some("server"), JobEnd::Lost(LostReason::Gone)),
        kept_gone_line(5, Some("server"))
    );
}

#[test]
fn each_news_item_has_its_sentence() {
    let kept = |id| KeptJob {
        id,
        log: format!("~/logs/{id}.log"),
    };
    let cases = [
        (
            Item::Restarted(vec![1]),
            "Process 1 was still running when Wisp exited, so it has stopped; its output file remains if it still exists.",
        ),
        (
            Item::Restarted(vec![1, 2, 3]),
            "Processes 1, 2 and 3 were still running when Wisp exited, so they have stopped; their output files remain where the files still exist.",
        ),
        (
            Item::Kept(vec![kept(4)]),
            "Process 4 keeps running from before the restart (started with keep_running); its output goes to ~/logs/4.log.",
        ),
        (
            Item::Kept(vec![kept(4), kept(5)]),
            "Processes 4 and 5 keep running from before the restart (started with keep_running); their output goes to their logs, listed by the process tool.",
        ),
        (
            Item::Unchecked(vec![6]),
            "Process 6 was still running when Wisp exited, and Wisp can't check here whether it still runs, so it wasn't stopped; its output file remains if it still exists.",
        ),
        (
            Item::Unchecked(vec![6, 7]),
            "Processes 6 and 7 were still running when Wisp exited, and Wisp can't check here whether they still run, so they weren't stopped; their output files remain where the files still exist.",
        ),
        (
            Item::Typed(8),
            "You typed into process 8 (the user attached to it).",
        ),
        (
            Item::Rewound(RewoundJob {
                id: 9,
                target: "exec sleep 30".to_owned(),
            }),
            "Process 9 (exec sleep 30) is running; it was started in turns the user rewound.",
        ),
    ];
    for (item, line) in cases {
        assert_eq!(item_line(&item).as_deref(), Some(line));
    }
    let ended = EndedJob {
        id: 3,
        target: "make".to_owned(),
        end: JobEnd::Exited(ExitStatus::Code(0)),
        unread: 2,
    };
    assert_eq!(
        item_line(&Item::Ended(ended.clone())),
        Some(end_line(3, "make", &ended.end, 2))
    );
    for empty in [
        Item::Restarted(Vec::new()),
        Item::Kept(Vec::new()),
        Item::Unchecked(Vec::new()),
    ] {
        assert_eq!(item_line(&empty), None);
    }
}

#[test]
fn a_rewound_line_cuts_a_long_target() {
    let line = rewound_line(&RewoundJob {
        id: 1,
        target: "x".repeat(200),
    });
    assert_eq!(
        line,
        format!(
            "Process 1 ({}) is running; {STARTED_IN_REWOUND_TURNS}.",
            cut_chars(&"x".repeat(200), LIST_TARGET_CHARS)
        )
    );
}

#[test]
fn each_secret_ending_has_its_letter() {
    let entered = |end_input| secret_entered("sudo password", 3, end_input);
    assert_eq!(
        entered(false),
        "The user entered the secret \"sudo password\" and Wisp typed it into process 3, then pressed Enter. You were not shown it; check the process to see whether it was accepted."
    );
    assert!(entered(true).contains("into process 3 and closed its input."));
    assert_eq!(
        secret_closed("sudo password"),
        "Not entered: the user closed the box asking for \"sudo password\", so nothing was typed. Don't wait for it; ask again if you still need it."
    );
    assert_eq!(
        secret_expired(3),
        format!(
            "Not entered: nobody entered the secret for process 3 within 10 minutes, so the box closed and nothing was typed. {REACH_ANOTHER_WAY}"
        )
    );
    assert_eq!(
        secret_window_gone(3),
        format!(
            "Not entered: the screen showing this chat closed, so the box for process 3 closed and nothing was typed. {ONCE_A_SCREEN}"
        )
    );
    assert_eq!(
        secret_not_typed(3, Some(SecretRefusal::Attached)),
        "Not asked: the user is typing into process 3 themselves."
    );
    assert!(secret_not_typed(3, None).starts_with("The secret could not be typed into process 3"));
}

#[test]
fn each_take_over_ending_has_its_letter_and_the_results_name_the_request() {
    assert_eq!(
        attach_typed(4),
        "The user typed into process 4 and detached. Read it with process to see where it stands."
    );
    assert_eq!(
        attach_looked(4),
        "The user attached to process 4 and detached without typing."
    );
    assert_eq!(
        attach_declined(4),
        "The user declined to type into process 4."
    );
    assert_eq!(
        attach_closed(4),
        "Not answered: the user closed your request to type into process 4."
    );
    assert_eq!(
        attach_process_ended(4, false),
        "Process 4 ended while the user was asked to type into it."
    );
    assert_eq!(
        attach_process_ended(4, true),
        "Process 4 ended while the user was asked to type into it. They typed into it first."
    );
    assert_eq!(
        attach_expired(4),
        "Not answered: nobody took up your request to type into process 4 within 10 minutes, so it closed."
    );
    assert_eq!(
        attach_window_gone(4),
        format!(
            "Not answered: the screen showing this chat closed, so your request to type into process 4 closed. {ONCE_A_SCREEN}"
        )
    );
    assert_eq!(
        attach_interrupted(4),
        "Not answered: Wisp stopped while the user was asked to type into process 4."
    );
    assert_eq!(
        attach_unavailable(),
        format!(
            "Not asked: no one can type into processes here: {NO_ONE_HERE}. {REACH_ANOTHER_WAY} {ONCE_A_SCREEN}"
        )
    );
    assert_eq!(
        attach_withdrawn(4),
        "Withdrawn: the user no longer sees your request to type into process 4."
    );
    assert!(attach_nothing_open(4).starts_with("Nothing to withdraw: no request of yours"));
    assert!(attach_user_typing(4).starts_with("Not withdrawn: the user is typing into process 4"));
    let asked = attach_asked(4);
    assert!(asked.starts_with("Asked. Your request to type into process 4 is open"));
    assert!(asked.contains("The request closes by itself after 10 minutes."));
    assert!(asked.ends_with("call process with id 4 and withdraw set to true."));
}

#[test]
fn a_busy_box_is_named_by_what_it_is() {
    let secret = OpenBox::Secret(SecretOpen {
        name: "sudo password".to_owned(),
        process: 3,
    });
    assert_eq!(
        box_busy(Some(&secret)),
        "Not asked: your box asking for \"sudo password\" for process 3 is still open. Withdraw it first (ask_secret with withdraw set to true), then ask again."
    );
    assert_eq!(
        box_busy(Some(&OpenBox::Attach(3))),
        "Not asked: your request that the user type into process 3 is still open. Withdraw it first (process with id 3 and withdraw set to true), then ask again."
    );
    assert_eq!(
        box_busy(None),
        "Not asked: another box or request is open on the user's screen. Ask again once it closes."
    );
}
