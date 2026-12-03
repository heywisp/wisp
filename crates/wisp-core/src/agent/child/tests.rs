use std::collections::{BTreeMap, BTreeSet};

use super::{NEVER_ASKS_USER, SESSION_ACCOUNTS, SESSION_ONLY, SESSION_SETTINGS};
use crate::test_guard::ticked;

const REASONS: [&str; 4] = [
    SESSION_SETTINGS,
    SESSION_ACCOUNTS,
    SESSION_ONLY,
    NEVER_ASKS_USER,
];

type Groups = BTreeMap<Option<&'static str>, BTreeSet<&'static str>>;

fn is_name(token: &str) -> bool {
    !token.is_empty() && token.chars().all(char::is_alphanumeric)
}

fn routed_by_code() -> Groups {
    let source = include_str!("../child.rs");
    let body = source
        .split_once("fn route_refusal")
        .unwrap()
        .1
        .split_once("\n}\n")
        .unwrap()
        .0;
    let mut groups = Groups::new();
    let mut pending = BTreeSet::new();
    for line in body
        .lines()
        .skip_while(|line| !line.contains("then_some(SESSION_SETTINGS)"))
        .skip(1)
    {
        for rest in line.split("ClientCommand::").skip(1) {
            let end = rest
                .find(|c: char| !c.is_alphanumeric())
                .unwrap_or(rest.len());
            pending.insert(&rest[..end]);
        }
        if let Some((_, tail)) = line.split_once("=> ") {
            let reason = match tail.trim_end_matches(',') {
                "None" => None,
                "Some(SESSION_ACCOUNTS)" => Some(SESSION_ACCOUNTS),
                "Some(SESSION_ONLY)" => Some(SESSION_ONLY),
                "Some(NEVER_ASKS_USER)" => Some(NEVER_ASKS_USER),
                other => panic!("route_refusal has an unread arm result: {other}"),
            };
            groups
                .entry(reason)
                .or_default()
                .extend(std::mem::take(&mut pending));
        }
    }
    groups
}

fn routed_by_docs() -> Groups {
    let docs = include_str!("../../../../../docs/agents.md");
    let paragraph = docs
        .lines()
        .find(|line| line.starts_with("`Child { agent, command }` carries"))
        .unwrap();
    let (runs, refused) = paragraph
        .split_once("The router (`route_refusal`) refuses the rest")
        .unwrap();
    let refused = refused
        .split_once("an unknown or ended agent gets")
        .unwrap()
        .0;
    let mut groups = Groups::new();
    let runs = ticked(runs)
        .into_iter()
        .filter(|token| is_name(token) && *token != "ChangeSettings")
        .collect();
    groups.insert(None, runs);
    let tokens = ticked(refused);
    for reason in REASONS {
        assert!(
            tokens.contains(&reason),
            "the doc lacks the reason: {reason}"
        );
    }
    let mut pending = BTreeSet::new();
    for token in tokens {
        if REASONS.contains(&token) {
            if !pending.is_empty() {
                groups
                    .entry(Some(token))
                    .or_default()
                    .extend(std::mem::take(&mut pending));
            }
        } else if is_name(token) {
            pending.insert(token);
        }
    }
    assert!(
        pending.is_empty(),
        "names after the last reason: {pending:?}"
    );
    groups
}

#[test]
fn the_agents_doc_lists_each_command_under_the_refusal_the_router_gives_it() {
    assert_eq!(routed_by_docs(), routed_by_code());
}
