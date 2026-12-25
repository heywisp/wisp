use crate::config::reset_time;

pub const USAGE_UNAVAILABLE: &str = "usage unavailable";
pub const REOPEN_TO_RETRY: &str = "reopen /usage to try again";
pub const THIS_CHAT: &str = "this chat";
pub const RESET_SINCE: &str = "reset since";
pub const CHECKING: &str = "checking";
pub const NO_USAGE: &str = "no subscription usage to show";
pub const NOT_PRICED: &str = "not priced";
pub const SPENT: &str = "Spent";
pub const API_EQUIVALENT: &str = "API equivalent";
pub const CHAT_SPEND: &str = "This chat";
pub const TODAY: &str = "Today";
pub const YESTERDAY: &str = "Yesterday";

pub fn all_chats(label: impl std::fmt::Display) -> String {
    format!("{label}, all chats")
}

pub const NO_LIMITS: &str = "no limits reported";

pub const WARNING_FROM_PERCENT: u64 = 75;
pub const OVER_FROM_PERCENT: u64 = 90;

pub fn login_again(name: &str) -> String {
    format!("/login --name {name}")
}

pub fn reset_since(at: Option<i64>, now: i64) -> bool {
    at.is_some() && reset_time(at, now).is_none()
}
