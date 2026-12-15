use std::collections::BTreeMap;

use jiff::{Timestamp, tz::TimeZone};
use wisp_plugin_api::usage::{self, Amount, Ledger, Spending};
use wisp_protocol::{AccountSpend, SpendDay, SpendWindow, agents::sum_spend};

use super::{KernelHost, Snapshot, accounts, locked};
use crate::{agents::endpoints, pricing::micros, session};

#[derive(PartialEq)]
pub(super) struct ReadLedger {
    valid_until: Timestamp,
    days: Vec<SpendDay>,
    window: SpendWindow,
}

impl KernelHost {
    pub(crate) fn read_spend(&self, snapshot: &Snapshot, now: Timestamp) -> bool {
        let zone = snapshot.clock.local_zone().unwrap_or(TimeZone::UTC);
        let today = now.to_zoned(zone.clone()).date();
        let Some(midnight) = today
            .tomorrow()
            .ok()
            .and_then(|day| day.at(0, 0, 0, 0).to_zoned(zone).ok())
        else {
            return false;
        };
        let (dir, lost) = &snapshot.spend_inputs;
        let (days, window) = crate::spend::read(dir.as_deref(), today, lost);
        let next = (!days.is_empty()).then(|| ReadLedger {
            valid_until: midnight.timestamp(),
            days,
            window,
        });
        let mut ledger = locked(&self.ledger);
        if *ledger == next {
            return false;
        }
        *ledger = next;
        true
    }

    pub(super) fn usage_spend(&self) -> Option<Spending> {
        let snapshot = self.snapshot();
        snapshot.root_spend.as_ref()?;
        let children = locked(&self.tree).nodes();
        let now = snapshot.clock.now();
        let cached = locked(&self.ledger);
        spending(
            &snapshot,
            &children,
            cached.as_ref().filter(|read| now < read.valid_until),
            now.as_second(),
        )
    }
}

fn spending(
    snapshot: &Snapshot,
    children: &[wisp_protocol::AgentEntry],
    cached: Option<&ReadLedger>,
    now: i64,
) -> Option<Spending> {
    let (root, spends) = snapshot.root_spend.as_ref()?;
    let mut spends = spends.clone();
    let chat = sum_spend(
        *root,
        children.iter().inspect(|child| {
            for (name, spend) in &child.accounts {
                spends.entry(name.clone()).or_default().add(*spend);
            }
        }),
    );
    let held = session::held();
    let accounts = snapshot
        .usage_accounts
        .iter()
        .map(|account| {
            let usage = account
                .usage
                .as_ref()
                .map(|usage| accounts::usage(usage, &snapshot.usage_cache, now, &held));
            let name = usage.as_ref().map_or_else(
                || accounts::shown_name(&account.name, &held),
                |row| row.name.clone(),
            );
            let (today, window) =
                cached.map_or((None, None), |read| read.for_account(&account.name));
            usage::AccountSpend {
                name,
                yours: account.yours,
                priced: account.priced,
                usage,
                chat: amount(spends.get(&account.name).copied().unwrap_or_default()),
                today,
                window,
            }
        })
        .collect();
    Some(Spending {
        accounts,
        chat: amount(chat),
        ledger: cached.map(ReadLedger::shown),
    })
}

fn amount(spent: AccountSpend) -> Amount {
    Amount {
        micros: micros(spent.usd),
        subscription_micros: spent.plan_usd.map(micros),
        at_least: spent.lower_bound,
    }
}

impl ReadLedger {
    fn for_account(&self, name: &str) -> (Option<Amount>, Option<Amount>) {
        let Some(name) = endpoints::shown_endpoint(name) else {
            return (None, None);
        };
        let lookup = |accounts: &BTreeMap<String, AccountSpend>, total: AccountSpend| {
            amount(accounts.get(name).copied().unwrap_or(AccountSpend {
                lower_bound: total.lower_bound
                    && accounts.values().all(|amount| amount.lower_bound),
                ..AccountSpend::default()
            }))
        };
        (
            self.days
                .first()
                .map(|day| lookup(&day.accounts, day.total)),
            Some(lookup(&self.window.accounts, self.window.total)),
        )
    }

    fn shown(&self) -> Ledger {
        Ledger {
            days: self
                .days
                .iter()
                .map(|day| usage::SpendDay {
                    day: day.day.clone(),
                    total: amount(day.total),
                })
                .collect(),
            window: amount(self.window.total),
            since: self.window.since.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
