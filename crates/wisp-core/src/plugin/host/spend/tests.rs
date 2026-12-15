use std::sync::Arc;

use wisp_protocol::{AgentEntry, Billing};

use super::*;
use crate::clock::ShiftedClock;
use crate::plugin::host::AccountBasis;
use crate::session::JsonlStore;
use crate::spend::tests::{append, cost};

fn spent(usd: f64, plan_usd: Option<f64>, lower_bound: bool) -> AccountSpend {
    AccountSpend {
        usd,
        plan_usd,
        lower_bound,
    }
}

fn account(name: &str, yours: bool) -> AccountBasis {
    AccountBasis {
        name: name.into(),
        yours,
        priced: true,
        usage: None,
    }
}

fn snapshot(root: &[(&str, AccountSpend)], names: &[&str]) -> Snapshot {
    let accounts: BTreeMap<_, _> = root
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect();
    let mut total = AccountSpend::default();
    for charge in accounts.values() {
        total.add(*charge);
    }
    Snapshot {
        root_spend: Some((total, accounts)),
        usage_accounts: names.iter().map(|name| account(name, false)).collect(),
        ..Snapshot::default()
    }
}

fn child(usd: f64, billing: Billing, accounts: &[(&str, AccountSpend)]) -> AgentEntry {
    let mut entry: AgentEntry = serde_json::from_value(serde_json::json!({
        "path": "/worker", "name": "worker", "model": "m", "effort": "low", "depth": 1,
        "state": {"state": "running"}, "activity": {"type": "idle"}, "spent_usd": usd,
    }))
    .unwrap();
    entry.billing = billing;
    entry.accounts = accounts
        .iter()
        .map(|(name, spend)| ((*name).to_owned(), *spend))
        .collect();
    entry
}

#[test]
fn each_account_shows_only_the_spend_it_served_and_unnamed_spend_counts_in_the_total() {
    let root = snapshot(
        &[
            ("sub", spent(1.0, Some(1.0), false)),
            ("api", spent(0.25, Some(0.0), false)),
        ],
        &["current", "sub", "api"],
    );
    let view = spending(&root, &[child(0.5, Billing::Metered, &[])], None, 0).unwrap();
    assert_eq!(
        view.accounts.iter().map(|a| a.chat).collect::<Vec<_>>(),
        [
            amount(AccountSpend::default()),
            amount(spent(1.0, Some(1.0), false)),
            amount(spent(0.25, Some(0.0), false))
        ]
    );
    assert_eq!(view.chat, amount(spent(1.75, Some(1.0), false)));
}

#[test]
fn a_childs_spend_counts_in_each_account_of_its_split_and_an_unknown_split_stays_unsplit() {
    let mut root = snapshot(&[("a", spent(0.5, Some(0.5), false))], &["a", "b"]);
    let worker = child(
        1.0,
        Billing::Mixed,
        &[
            ("a", spent(0.25, Some(0.25), false)),
            ("b", spent(0.5, None, false)),
        ],
    );
    let view = spending(&root, std::slice::from_ref(&worker), None, 0).unwrap();
    assert_eq!(
        view.accounts[0].chat,
        amount(spent(0.75, Some(0.75), false))
    );
    assert_eq!(view.accounts[1].chat, amount(spent(0.5, None, false)));
    assert_eq!(view.chat, amount(spent(1.5, None, false)));
    root.root_spend = None;
    assert!(spending(&root, &[worker], None, 0).is_none());
}

#[test]
fn a_zero_dollar_lower_bound_still_marks_the_endpoint_estimate() {
    let root = snapshot(&[], &["api", "other"]);
    let worker = child(
        0.0,
        Billing::Metered,
        &[("api", spent(0.0, Some(0.0), true))],
    );
    let view = spending(&root, &[worker], None, 0).unwrap();
    assert!(view.accounts[0].chat.at_least);
    assert!(!view.accounts[1].chat.at_least);
}

#[test]
fn all_chat_lookups_keep_the_kernel_totals_and_unlisted_accounts_out_of_blocks() {
    let root = snapshot(&[], &["listed", "zero"]);
    let mut ledger = ReadLedger {
        valid_until: Timestamp::MAX,
        days: vec![SpendDay {
            day: "2026-11-14".into(),
            accounts: [
                ("listed".into(), spent(2.0, Some(0.0), false)),
                ("gone".into(), spent(7.0, Some(7.0), true)),
            ]
            .into(),
            total: spent(9.0, Some(7.0), true),
        }],
        window: SpendWindow {
            since: Some("2026-11-12".into()),
            accounts: [("listed".into(), spent(8.0, None, true))].into(),
            total: spent(500.0, None, true),
        },
    };
    let view = spending(&root, &[], Some(&ledger), 0).unwrap();
    assert_eq!(view.accounts.len(), 2);
    assert_eq!(
        view.accounts[0].today,
        Some(amount(ledger.days[0].accounts["listed"]))
    );
    assert_eq!(
        view.accounts[0].window,
        Some(amount(ledger.window.accounts["listed"]))
    );
    assert_eq!(
        view.accounts[1].today,
        Some(amount(spent(0.0, Some(0.0), false)))
    );
    assert_eq!(
        view.accounts[1].window,
        Some(amount(spent(0.0, Some(0.0), true)))
    );
    let all = view.ledger.unwrap();
    assert_eq!(all.days[0].total, amount(ledger.days[0].total));
    assert_eq!(all.window, amount(ledger.window.total));
    assert_eq!(all.since, ledger.window.since);
    ledger.days[0].accounts.clear();
    assert!(ledger.for_account("zero").0.unwrap().at_least);
}

#[test]
fn held_and_key_shaped_names_are_scrubbed_but_only_unambiguous_accounts_get_ledger_shares() {
    let held = "held-spend-name-canary";
    session::register_secrets([held.to_owned()]);
    let root = snapshot(
        &[],
        &[
            "pastedkeyCANARY1234567890123",
            "api",
            "pastedkeyCANARY9876543210987",
            held,
        ],
    );
    let subtotal = spent(9.0, Some(0.0), false);
    let accounts = [
        ("(not shown)".into(), subtotal),
        (held.into(), spent(2.0, Some(0.0), false)),
    ]
    .into();
    let ledger = ReadLedger {
        valid_until: Timestamp::MAX,
        days: vec![SpendDay {
            accounts,
            ..SpendDay::default()
        }],
        window: SpendWindow {
            total: subtotal,
            ..SpendWindow::default()
        },
    };
    let view = spending(&root, &[], Some(&ledger), 0).unwrap();
    for index in [0, 2] {
        let row = &view.accounts[index];
        assert_eq!(row.name, "(not shown)");
        assert_eq!((row.today, row.window), (None, None));
    }
    assert_eq!(view.accounts[1].name, "api");
    assert!(view.accounts[1].today.is_some());
    assert_eq!(view.accounts[3].name, "(not shown)");
    assert_eq!(
        view.accounts[3].today,
        Some(amount(spent(2.0, Some(0.0), false)))
    );
    assert_eq!(view.ledger.unwrap().window, amount(subtotal));
}

#[test]
fn the_cached_ledger_expires_at_local_midnight_without_a_zone_lookup_in_the_call() {
    let dir = crate::test_guard::dir();
    let sessions = dir.path().join("sessions");
    let mut store = JsonlStore::open(&sessions).unwrap();
    let day: jiff::civil::Date = "2026-11-14".parse().unwrap();
    append(&mut store, day, "api", cost(1.0, Billing::Metered));
    let midnight: Timestamp = "2026-11-15T08:00:00Z".parse().unwrap();
    let start = midnight
        .checked_sub(jiff::SignedDuration::from_secs(1))
        .unwrap();
    let clock = Arc::new(ShiftedClock::at(
        start,
        Some(TimeZone::fixed(jiff::tz::Offset::from_hours(-8).unwrap())),
    ));
    let host = KernelHost::new();
    host.publish(Snapshot {
        clock: clock.clone(),
        spend_inputs: (Some(sessions), Default::default()),
        ..snapshot(&[], &["api"])
    });
    let snap = host.snapshot();
    assert!(host.usage_spend().unwrap().ledger.is_none());
    assert!(host.read_spend(&snap, start));
    assert_eq!(
        host.usage_spend().unwrap().ledger.unwrap().days[0].day,
        "2026-11-14"
    );
    clock.set(midnight);
    let expired = host.usage_spend().unwrap();
    assert!(expired.ledger.is_none());
    assert_eq!(
        (expired.accounts[0].today, expired.accounts[0].window),
        (None, None)
    );
    assert_eq!(clock.zone_reads(), 1);
    assert!(host.read_spend(&snap, midnight));
    let spending = host.usage_spend().unwrap();
    assert_eq!(spending.ledger.unwrap().days[0].day, "2026-11-15");
    assert_eq!(spending.accounts[0].today.unwrap().micros, 0);
    assert_eq!(clock.zone_reads(), 2);
}
