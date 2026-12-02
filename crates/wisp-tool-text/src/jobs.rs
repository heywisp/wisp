use wisp_plugin_api::host::{JobEnd, SecretRefusal, StoppedBy};
use wisp_plugin_api::prompt::{Item, KeptJob, LostJob, RewoundJob};
use wisp_plugin_api::questions::OpenBox;
use wisp_plugin_api::types::ExitStatus;

use crate::output::{INLINE_LIMIT, and_list, count, cut_chars, line_range, seconds};
use crate::prompts::{
    NO_ONE_HERE, ONCE_A_SCREEN, REACH_ANOTHER_WAY, box_asking_for, limit_words, request_to_type,
};
use crate::question::{PROCESS_TOOL, SECRET_TOOL, WITHDRAW_FIELD};

pub const LIST_TARGET_CHARS: usize = 60;
pub const SHOWN_LINE: usize = 1024;
pub const READ_LIMIT: usize = INLINE_LIMIT;
pub const SEPARATOR: &str = "--";
pub const BASH_ARGS: [&str; 3] = ["--noprofile", "--norc", "-c"];

pub fn are(a: u64, b: u64) -> &'static str {
    if a == b { "is" } else { "are" }
}

pub fn gap_text(a: u64, b: u64) -> String {
    format!("[… {} {} no longer kept …]", line_range(a, b), are(a, b))
}

pub fn cut_line(text: &str) -> String {
    if text.len() <= SHOWN_LINE {
        return text.to_owned();
    }
    let mut at = SHOWN_LINE;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    format!(
        "{}[… {} more on this line …]",
        &text[..at],
        count((text.len() - at) as u64, "byte")
    )
}

pub const KEEP_IN_CHILD: &str = "`keep_running` isn't available to a child agent, whose processes end with it while Wisp keeps running";
pub const KEEP_NEEDS_BACKGROUND: &str = "`keep_running` needs `run_in_background`";
pub const KEEP_NO_TTY: &str = "a terminal process can't outlive Wisp, which owns its terminal; run it without tty and talk to it over a socket or port, for example a VM's serial console on a telnet port";
pub const KEEP_NO_LIMIT_WHY: &str = "nothing enforces a limit once Wisp has exited";
pub const KEPT_WORDS: &str = "running, keeps running after Wisp exits";
pub const KEPT_RESTORED_LIST: &str = "started before the restart with keep_running";

pub fn keep_no_limit() -> String {
    format!("`keep_running` takes no `timeout_ms` above 0: {KEEP_NO_LIMIT_WHY}")
}

pub fn kept_no_limit(id: u32) -> String {
    format!(
        "process {id} keeps running after Wisp exits, so it takes no time limit: {KEEP_NO_LIMIT_WHY}"
    )
}

pub fn kept_result_line(log: &str) -> String {
    format!(
        "It keeps running after Wisp exits; its output goes to {log}. Stop it with the process tool."
    )
}

pub fn kept_restored_refusal(id: u32, log: Option<&str>) -> String {
    let lead = format!("Process {id} was started before the restart, so Wisp can only stop it");
    match log {
        Some(log) => format!("{lead}; read its log with tail or grep in bash: {log}"),
        None => format!("{lead}."),
    }
}

pub fn unchecked_refusal(id: u32) -> String {
    format!(
        "Process {id} may still be running from before the restart, but Wisp can't check here that it is the process it started, so it won't signal it."
    )
}

pub fn no_process(id: impl std::fmt::Display) -> String {
    format!("there is no process {id}")
}

pub fn secret_unavailable() -> String {
    format!(
        "Not asked: no one can enter a secret here: {NO_ONE_HERE}. {REACH_ANOTHER_WAY} {ONCE_A_SCREEN}"
    )
}

pub const SECRET_WITHDRAWN: &str =
    "Withdrawn: the user no longer sees your box asking for a secret, and nothing was typed.";
pub const SECRET_NOTHING_OPEN: &str = "Nothing to withdraw: no box of yours asking for a secret is open. If the user entered it, a message says so.";
pub const SECRET_NOTHING_OPEN_MESSAGE: &str = "no secret box is open";

fn secret_after(end_input: bool, past: bool) -> &'static str {
    match (end_input, past) {
        (true, true) => " and closed its input",
        (true, false) => " and closes its input",
        (false, true) => ", then pressed Enter",
        (false, false) => ", then presses Enter",
    }
}

pub fn secret_asked(name: &str, id: u32, end_input: bool) -> String {
    format!(
        "Asked. A box asking for \"{name}\" is open on the user's screen. Once they enter it, Wisp types it into process {id}{} and a later message tells you, never with the secret. Until then, go on with any work that doesn't need it, and end your turn when nothing is left. The box closes by itself after {}. If you no longer need it, withdraw it: call {SECRET_TOOL} with {WITHDRAW_FIELD} set to true.",
        secret_after(end_input, false),
        limit_words()
    )
}

pub fn box_busy(open: Option<&OpenBox>) -> String {
    match open {
        Some(OpenBox::Secret(open)) => format!(
            "Not asked: your {} is still open. Withdraw it first ({SECRET_TOOL} with {WITHDRAW_FIELD} set to true), then ask again.",
            box_asking_for(&open.name, &format!("process {}", open.process))
        ),
        Some(OpenBox::Attach(id)) => format!(
            "Not asked: your {} is still open. Withdraw it first ({PROCESS_TOOL} with id {id} and {WITHDRAW_FIELD} set to true), then ask again.",
            request_to_type(&format!("process {id}"))
        ),
        None => "Not asked: another box or request is open on the user's screen. Ask again once it closes.".to_owned(),
    }
}

pub fn secret_refused(refusal: SecretRefusal, id: u32) -> String {
    match refusal {
        SecretRefusal::NoProcess => format!("Not asked: {}.", no_process(id)),
        SecretRefusal::Ended => format!("Not asked: process {id} has ended."),
        SecretRefusal::ShowsInput => format!("Not typed: process {id}'s terminal would show what is typed, so the secret would land in its output. If it hasn't reached its prompt yet, wait for the prompt and call again; otherwise start the command again without tty so that it reads the secret from standard input."),
        SecretRefusal::NoInput => format!("Not asked: process {id} takes no input. Start the command with run_in_background, which keeps its standard input open, and call again."),
        SecretRefusal::Attached => format!("Not asked: the user is typing into process {id} themselves."),
        SecretRefusal::TooLong => "Not typed: the secret is longer than one terminal line can take. Start the command again without tty so that it reads standard input.".to_owned(),
    }
}

pub fn secret_not_typed(id: u32, refusal: Option<SecretRefusal>) -> String {
    match refusal {
        Some(refusal) => secret_refused(refusal, id),
        None => format!(
            "The secret could not be typed into process {id}: its input closed or the write stopped part-way. Check the process, and ask again if it still waits."
        ),
    }
}

pub fn secret_entered(name: &str, id: u32, end_input: bool) -> String {
    format!(
        "The user entered the secret \"{name}\" and Wisp typed it into process {id}{}. You were not shown it; check the process to see whether it was accepted.",
        secret_after(end_input, true)
    )
}

pub fn secret_closed(name: &str) -> String {
    format!(
        "Not entered: the user closed the box asking for \"{name}\", so nothing was typed. Don't wait for it; ask again if you still need it."
    )
}

pub fn secret_process_ended(id: u32) -> String {
    format!("Process {id} ended before the user entered the secret, so nothing was typed.")
}

pub fn secret_expired(id: u32) -> String {
    format!(
        "Not entered: nobody entered the secret for process {id} within {}, so the box closed and nothing was typed. {REACH_ANOTHER_WAY}",
        limit_words()
    )
}

pub fn secret_window_gone(id: u32) -> String {
    format!(
        "Not entered: the screen showing this chat closed, so the box for process {id} closed and nothing was typed. {ONCE_A_SCREEN}"
    )
}

pub fn secret_interrupted(id: u32) -> String {
    format!(
        "Not entered: Wisp stopped while the box for process {id} was open, so nothing was typed. Ask again if the process still waits."
    )
}

pub fn attach_unavailable() -> String {
    format!(
        "Not asked: no one can type into processes here: {NO_ONE_HERE}. {REACH_ANOTHER_WAY} {ONCE_A_SCREEN}"
    )
}

pub fn attach_unavailable_child(id: u32) -> String {
    format!(
        "Not asked: only main can reach the user, and you are a child agent. Leave process {id} running and say in your report what it needs and why; never ask another agent for a password or other secret."
    )
}

pub fn attach_asked(id: u32) -> String {
    format!(
        "Asked. Your request to type into process {id} is open on the user's screen; a later message tells you when they have typed and detached, decline, or the process ends. Until then, don't type into process {id} yourself; go on with other work, and end your turn when nothing is left. The request closes by itself after {}. If it stops mattering, withdraw it: call {PROCESS_TOOL} with id {id} and {WITHDRAW_FIELD} set to true.",
        limit_words()
    )
}

pub fn attach_withdrawn(id: u32) -> String {
    format!("Withdrawn: the user no longer sees your request to type into process {id}.")
}

pub fn attach_nothing_open(id: u32) -> String {
    format!(
        "Nothing to withdraw: no request of yours to type into process {id} is open. If the user answered it, a message says so."
    )
}

pub fn attach_nothing_open_message(id: u32) -> String {
    format!("no request to type into process {id} is open")
}

pub fn attach_user_typing(id: u32) -> String {
    format!(
        "Not withdrawn: the user is typing into process {id} now; a message tells you when they detach."
    )
}

pub fn attach_typed(id: u32) -> String {
    format!(
        "The user typed into process {id} and detached. Read it with {PROCESS_TOOL} to see where it stands."
    )
}

pub fn attach_looked(id: u32) -> String {
    format!("The user attached to process {id} and detached without typing.")
}

pub fn attach_declined(id: u32) -> String {
    format!("The user declined to type into process {id}.")
}

pub fn attach_closed(id: u32) -> String {
    format!("Not answered: the user closed your request to type into process {id}.")
}

pub fn attach_process_ended(id: u32, typed: bool) -> String {
    let first = if typed {
        " They typed into it first."
    } else {
        ""
    };
    format!("Process {id} ended while the user was asked to type into it.{first}")
}

pub fn attach_expired(id: u32) -> String {
    format!(
        "Not answered: nobody took up your request to type into process {id} within {}, so it closed.",
        limit_words()
    )
}

pub fn attach_window_gone(id: u32) -> String {
    format!(
        "Not answered: the screen showing this chat closed, so your request to type into process {id} closed. {ONCE_A_SCREEN}"
    )
}

pub fn attach_interrupted(id: u32) -> String {
    format!("Not answered: Wisp stopped while the user was asked to type into process {id}.")
}

pub fn numbered(id: u32, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("{id} ({})", cut_chars(label, LIST_TARGET_CHARS)),
        None => id.to_string(),
    }
}

pub fn kept_gone_line(id: u32, target: Option<&str>) -> String {
    format!(
        "Process {}, kept running from before the restart, is no longer running.",
        numbered(id, target)
    )
}

pub fn typed_line(id: u32) -> String {
    format!("You typed into process {id} (the user attached to it).")
}

pub fn ended_sentence(id: u32, end: &JobEnd) -> String {
    ended_sentence_named(&format!("Process {id}"), end)
}

pub fn ended_sentence_named(subject: &str, end: &JobEnd) -> String {
    match end {
        JobEnd::Exited(ExitStatus::Code(code)) => format!("{subject} exited with code {code}."),
        JobEnd::Exited(ExitStatus::Signal(signal)) => {
            format!("{subject} was ended by signal {signal}.")
        }
        JobEnd::Stopped(by) => match by {
            StoppedBy::Model => format!("{subject} was stopped."),
            StoppedBy::User => format!("{subject} was stopped by the user."),
            StoppedBy::SessionEnded => format!("{subject} was stopped when the session ended."),
            StoppedBy::TimeLimit(after_ms) => format!(
                "{subject} was stopped at its {} time limit.",
                seconds(*after_ms)
            ),
        },
        JobEnd::Lost(_) => format!("{subject} ended when Wisp restarted."),
        JobEnd::Failed(message) => format!("{subject} failed: {message}."),
    }
}

pub fn end_line(id: u32, target: &str, end: &JobEnd, unread: u64) -> String {
    let subject = format!("Process {}", numbered(id, Some(target)));
    let sentence = ended_sentence_named(&subject, end);
    if unread == 0 {
        return sentence;
    }
    let bare = sentence.strip_suffix('.').unwrap_or(&sentence);
    format!("{bare}; {} you haven't read.", count(unread, "line"))
}

pub const WAKE_LINE: &str =
    "The user didn't send this message; Wisp sent it because background processes ended.";

pub const STARTED_IN_REWOUND_TURNS: &str = "it was started in turns the user rewound";

fn listed(ids: &[u32]) -> String {
    and_list(&ids.iter().map(u32::to_string).collect::<Vec<_>>())
}

pub fn restarted_line(ids: &[u32]) -> Option<String> {
    match ids {
        [] => None,
        [id] => Some(format!(
            "Process {id} was still running when Wisp exited, so it has stopped; its output file \
remains if it still exists."
        )),
        _ => Some(format!(
            "Processes {} were still running when Wisp exited, so they have stopped; their output \
files remain where the files still exist.",
            listed(ids)
        )),
    }
}

pub fn kept_line(kept: &[KeptJob]) -> Option<String> {
    match kept {
        [] => None,
        [KeptJob { id, log }] => Some(format!(
            "Process {id} keeps running from before the restart (started with keep_running); its \
output goes to {log}."
        )),
        _ => {
            let ids: Vec<u32> = kept.iter().map(|k| k.id).collect();
            Some(format!(
                "Processes {} keep running from before the restart (started with keep_running); \
their output goes to their logs, listed by the process tool.",
                listed(&ids)
            ))
        }
    }
}

pub fn unchecked_line(ids: &[u32]) -> Option<String> {
    match ids {
        [] => None,
        [id] => Some(format!(
            "Process {id} was still running when Wisp exited, and Wisp can't check here whether it \
still runs, so it wasn't stopped; its output file remains if it still exists."
        )),
        _ => Some(format!(
            "Processes {} were still running when Wisp exited, and Wisp can't check here whether \
they still run, so they weren't stopped; their output files remain where the files still exist.",
            listed(ids)
        )),
    }
}

pub fn lost_line(job: &LostJob) -> String {
    let LostJob { id, target, end } = job;
    let subject = format!("Process {}", numbered(*id, target.as_deref()));
    match end {
        JobEnd::Lost(_) => kept_gone_line(*id, target.as_deref()),
        JobEnd::Failed(message) => {
            let message = message.trim_end_matches(['.', ' ']);
            format!("{subject} failed before Wisp restarted: {message}.")
        }
        _ => {
            let sentence = ended_sentence_named(&subject, end);
            let bare = sentence.strip_suffix('.').unwrap_or(&sentence);
            format!("{bare} before Wisp restarted.")
        }
    }
}

pub fn rewound_line(job: &RewoundJob) -> String {
    format!(
        "Process {} is running; {STARTED_IN_REWOUND_TURNS}.",
        numbered(job.id, Some(&job.target))
    )
}

pub fn item_line(item: &Item) -> Option<String> {
    match item {
        Item::Restarted(ids) => restarted_line(ids),
        Item::Kept(kept) => kept_line(kept),
        Item::Unchecked(ids) => unchecked_line(ids),
        Item::Lost(job) => Some(lost_line(job)),
        Item::Ended(job) => Some(end_line(job.id, &job.target, &job.end, job.unread)),
        Item::Typed(id) => Some(typed_line(*id)),
        Item::Rewound(job) => Some(rewound_line(job)),
    }
}

pub fn state_sentence(id: u32, end: Option<&JobEnd>) -> String {
    match end {
        None => format!("Process {id} is running."),
        Some(end) => ended_sentence(id, end),
    }
}

pub fn state_words_for(end: Option<&JobEnd>, terminal: bool) -> String {
    match end {
        None if terminal => "running in a terminal".to_owned(),
        _ => state_words(end),
    }
}

pub fn state_words(end: Option<&JobEnd>) -> String {
    let Some(end) = end else {
        return "running".to_owned();
    };
    match end {
        JobEnd::Exited(ExitStatus::Code(code)) => format!("exited with code {code}"),
        JobEnd::Exited(ExitStatus::Signal(signal)) => format!("ended by signal {signal}"),
        JobEnd::Stopped(by) => match by {
            StoppedBy::Model => "stopped".to_owned(),
            StoppedBy::User => "stopped by the user".to_owned(),
            StoppedBy::SessionEnded => "stopped at the session's end".to_owned(),
            StoppedBy::TimeLimit(after_ms) => {
                format!("stopped at its {} limit", seconds(*after_ms))
            }
        },
        JobEnd::Lost(_) => "ended when Wisp restarted".to_owned(),
        JobEnd::Failed(_) => "failed".to_owned(),
    }
}

#[cfg(test)]
mod tests;
