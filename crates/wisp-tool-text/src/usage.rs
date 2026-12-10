use crate::config::reset_time;

pub const USAGE_UNAVAILABLE: &str = "usage unavailable";
pub const THIS_CHAT: &str = "this chat";
pub const RESET_SINCE: &str = "reset since";
pub const CHECKING: &str = "checking";
pub const NO_LIMITS: &str = "no limits reported";

pub const WARNING_FROM_PERCENT: u64 = 75;
pub const OVER_FROM_PERCENT: u64 = 90;

pub fn login_again(name: &str) -> String {
    format!("/login --name {name}")
}

pub fn reset_since(at: Option<i64>, now: i64) -> bool {
    at.is_some() && reset_time(at, now).is_none()
}
