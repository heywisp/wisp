use wisp_plugin_api::types::{Action, Display, OutputKind, Verbs};

use crate::question::WITHDRAW_FIELD;

pub const PROMPT_LIMIT_MS: u64 = 600_000;

pub const NO_ONE_HERE: &str = "this session has no user, or no screen shows this chat right now";
pub const REACH_ANOTHER_WAY: &str = "Don't ask for the secret in the chat or from another agent; say what the process needs through the channel you reach the user on.";
pub const ONCE_A_SCREEN: &str = "Ask again only once a screen shows this chat.";

pub fn limit_words() -> String {
    format!("{} minutes", PROMPT_LIMIT_MS / 60_000)
}

pub fn withdraw_description(what: &str) -> String {
    format!(
        "Set to true, with no other field, to take {what} off the user's screen instead of asking."
    )
}

pub fn withdraw_check(given: Option<Option<bool>>, alone: bool) -> Result<bool, String> {
    match given {
        None => Ok(false),
        Some(_) if !alone => Err(format!(
            "give `{WITHDRAW_FIELD}` with no other field, or leave it out to ask"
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
