use crate::config::LimitWindow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageState {
    Ok,
    Stale,
    Checking,
    SignedOut,
    Off,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub name: String,
    pub yours: bool,
    pub state: UsageState,
    pub limited: bool,
    pub retry_at: Option<i64>,
    pub reason: Option<String>,
    pub retry: bool,
    pub windows: Vec<LimitWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amount {
    pub micros: u64,
    pub subscription_micros: Option<u64>,
    pub at_least: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendDay {
    pub day: String,
    pub total: Amount,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ledger {
    pub days: Vec<SpendDay>,
    pub window: Amount,
    pub since: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountSpend {
    pub name: String,
    pub yours: bool,
    pub priced: bool,
    pub usage: Option<AccountUsage>,
    pub chat: Amount,
    pub today: Option<Amount>,
    pub window: Option<Amount>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spending {
    pub accounts: Vec<AccountSpend>,
    pub chat: Amount,
    pub ledger: Option<Ledger>,
}

pub trait Usage: Send + Sync {
    fn accounts(&self) -> Vec<AccountUsage>;
    fn spend(&self) -> Option<Spending>;
}

impl Usage for () {
    fn accounts(&self) -> Vec<AccountUsage> {
        Vec::new()
    }

    fn spend(&self) -> Option<Spending> {
        None
    }
}
