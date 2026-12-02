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
