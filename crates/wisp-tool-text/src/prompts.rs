use wisp_plugin_api::prompt::{Prior, Rendered};
use wisp_plugin_api::questions::{OpenPrompt, Prompt};
use wisp_plugin_api::types::{Action, Display, OutputKind, Verbs};

use crate::output::and_list;
use crate::question::WITHDRAW_FIELD;

pub const PROMPT_LIMIT_MS: u64 = 600_000;

pub const NO_ONE_HERE: &str = "this session has no user, or no screen shows this chat right now";
pub const REACH_ANOTHER_WAY: &str = "Don't ask for the secret in the chat or from another agent; say what the process needs through the channel you reach the user on.";
pub const ONCE_A_SCREEN: &str = "Ask again only once a screen shows this chat.";

pub fn limit_words() -> String {
    format!("{} minutes", PROMPT_LIMIT_MS / 60_000)
}

fn withdraw_with(with: &[&str]) -> String {
    if with.is_empty() {
        return "no other field".to_owned();
    }
    let fields: Vec<String> = with.iter().map(|field| format!("`{field}`")).collect();
    format!("only {}", and_list(&fields))
}

pub fn withdraw_description(what: &str, with: &[&str]) -> String {
    format!(
        "Set to true, with {}, to take {what} off the user's screen instead of asking.",
        withdraw_with(with)
    )
}

pub fn withdraw_check(
    given: Option<Option<bool>>,
    alone: bool,
    with: &[&str],
) -> Result<bool, String> {
    match given {
        None => Ok(false),
        Some(_) if !alone => Err(format!(
            "give `{WITHDRAW_FIELD}` with {}, or leave it out to ask",
            withdraw_with(with)
        )),
        Some(Some(true)) => Ok(true),
        Some(_) => Err(format!(
            "`{WITHDRAW_FIELD}` must be true; leave it out to ask"
        )),
    }
}

fn prompt_word(prompt: Prompt) -> &'static str {
    match prompt {
        Prompt::Questions => "questions",
        Prompt::Secret => "secret",
        Prompt::Attach => "attach",
    }
}

pub fn box_asking_for(name: &str, target: &str) -> String {
    format!("box asking for \"{name}\" for {target}")
}

pub fn request_to_type(target: &str) -> String {
    format!("request that the user type into {target}")
}

fn open_item(open: &OpenPrompt) -> String {
    let target = open
        .process
        .map_or_else(|| "a process".to_owned(), |n| format!("process {n}"));
    match open.prompt {
        Prompt::Questions if open.title.is_empty() => "your questions".to_owned(),
        Prompt::Questions => format!("your questions ({})", open.title),
        Prompt::Secret => format!("the {}", box_asking_for(&open.title, &target)),
        Prompt::Attach => format!("your {}", request_to_type(&target)),
    }
}

const NOTHING_STILL_OPEN: &str = "Nothing you asked the user is open on their screen any more.";

pub fn open_line(open: &[OpenPrompt], previous: &Prior) -> Rendered {
    let snapshot = open
        .iter()
        .map(|item| format!("{}\t{}", prompt_word(item.prompt), item.call_id))
        .collect::<Vec<_>>()
        .join("\n");
    let text = if snapshot == previous.seen().unwrap_or_default() {
        None
    } else if open.is_empty() {
        Some(NOTHING_STILL_OPEN.to_owned())
    } else {
        let items: Vec<String> = open.iter().map(open_item).collect();
        Some(format!(
            "Still open on the user's screen: {}. What happens to each comes in a later message; to withdraw one that no longer matters, call the tool that opened it with {WITHDRAW_FIELD} set to true.",
            items.join("; ")
        ))
    };
    Rendered { snapshot, text }
}

pub fn withdraw_display(tool: &str, target: &str) -> Display {
    Display {
        action: Action::Other(tool.to_owned()),
        verbs: Some(Verbs {
            doing: "Withdrawing".to_owned(),
            done: "Withdrew".to_owned(),
            failed: "couldn't withdraw".to_owned(),
        }),
        target: target.to_owned(),
        output: OutputKind::None,
        view: None,
        title: None,
    }
}

#[cfg(test)]
mod tests;
