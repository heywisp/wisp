pub const PROMPT_LIMIT_MS: u64 = 600_000;

pub const NO_ONE_HERE: &str = "this session has no user, or no screen shows this chat right now";
pub const REACH_ANOTHER_WAY: &str = "Don't ask for the secret in the chat or from another agent; say what the process needs through the channel you reach the user on.";
pub const ONCE_A_SCREEN: &str = "Ask again only once a screen shows this chat.";

pub fn limit_words() -> String {
    format!("{} minutes", PROMPT_LIMIT_MS / 60_000)
}
