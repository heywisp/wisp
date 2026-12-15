use super::*;

const BASE: &str = "1111111111111111111111111111111111111111";

const TREE: &str = "2222222222222222222222222222222222222222";

const CLASSES: &str = r#"
[[review.class]]
name = "normal"
reviews = 1

[[review.class]]
name = "careful"
reviews = 2
signoff = true
routes = [
    { name = "one-review", reviews = 1, signoff = true, chosen_by = ["user", "main"] },
    { name = "review-only", reviews = 1, chosen_by = ["user"] },
]
"#;

const INDEPENDENCE_NONE: &str = "[review]\nindependence = \"none\"\n";

const NORMAL_RULE: &str = r#"
[[review.rule]]
class = "normal"
paths = ["docs/", "README.md"]
"#;

const CAREFUL_RULE: &str = r#"
[[review.rule]]
class = "careful"
paths = ["tools/", "docs/secret/"]
"#;

const CAREFUL_LINE: &str =
    "careful: 2 reviews on different models, neither the author's, then a sign-off";

const ROUTES_LINE: &str = "  shorter routes: one-review (1 review and a sign-off; user or main), review-only (1 review; user)";

fn table(parts: &[&str]) -> Table {
    Table::parse(&parts.concat()).unwrap()
}

fn paths(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn record(
    authors: &[&str],
    route: &str,
    chosen_by: Option<Chooser>,
    approvals: &[(Stage, &str)],
) -> Record {
    Record {
        base: BASE.to_owned(),
        tree: TREE.to_owned(),
        authors: authors.iter().map(|model| (*model).to_owned()).collect(),
        route: route.to_owned(),
        chosen_by,
        approval: approvals
            .iter()
            .map(|(stage, model)| Approval {
                stage: *stage,
                model: (*model).to_owned(),
            })
            .collect(),
    }
}

fn verdict(table: &Table, changed: &[&str], record: &Record) -> Result<String, String> {
    let models = ModelTable::shipped().unwrap();
    table
        .classify(&paths(changed))
        .check(record, BASE, TREE, &models)
}

#[test]
fn the_strictest_matching_class_wins_whatever_the_rule_order() {
    let changed = paths(&["docs/a.md", "docs/secret/x"]);
    let want = format!("{CAREFUL_LINE}\n  docs/secret/x\n{ROUTES_LINE}");
    for parts in [
        [CLASSES, NORMAL_RULE, CAREFUL_RULE],
        [CLASSES, CAREFUL_RULE, NORMAL_RULE],
    ] {
        assert_eq!(table(&parts).classify(&changed).describe(), want);
    }
    let table = table(&[CLASSES, NORMAL_RULE, CAREFUL_RULE]);
    assert_eq!(
        table.classify(&paths(&["docs/a.md"])).describe(),
        "normal: 1 review on a model other than the author's\n  docs/a.md"
    );
}

#[test]
fn a_path_no_rule_names_gets_the_strictest_class() {
    let table = table(&[CLASSES, NORMAL_RULE, CAREFUL_RULE]);
    for stray in ["elsewhere/x", "docs", "README.md.bak", "doc/a.md"] {
        let need = table.classify(&paths(&["docs/a.md", stray]));
        assert_eq!(
            need.describe(),
            format!("{CAREFUL_LINE}\n  {stray} (no rule names it)\n{ROUTES_LINE}")
        );
    }
    assert_eq!(Table::builtin().classify(&[]).describe().lines().count(), 1);
    assert_eq!(
        table.classify(&[]).describe(),
        format!("{CAREFUL_LINE}\n{ROUTES_LINE}")
    );
    let unnamed = |names: &[&str]| table.classify(&paths(names)).has_unnamed();
    assert!(unnamed(&["docs/a.md", "elsewhere/x"]));
    assert!(!unnamed(&["docs/a.md", "tools/x"]));
}

#[test]
fn a_table_that_breaks_its_ladder_or_repeats_a_path_is_refused() {
    let careful_first = r#"
[[review.class]]
name = "careful"
reviews = 2
signoff = true

[[review.class]]
name = "normal"
reviews = 1
"#;
    let no_signoff = r#"
[[review.class]]
name = "careful"
reviews = 2
signoff = true

[[review.class]]
name = "stricter"
reviews = 3
"#;
    let unknown_key = CLASSES.replace("reviews = 1\n", "reviews = 1\ncolour = \"red\"\n");
    let unknown_independence = format!("[review]\nindependence = \"other\"\n{CLASSES}");
    let refused = |text: &str, wanted: &str| {
        let error = Table::parse(text).unwrap_err();
        assert!(error.contains(wanted), "{error}");
    };
    refused(careful_first, "asks for less");
    refused(no_signoff, "asks for less");
    refused(&unknown_key, "colour");
    refused(&unknown_independence, "unknown variant");
    refused(
        &CLASSES.replace("\"one-review\"", "\"full\""),
        "cannot be named full",
    );
    refused(
        &CLASSES.replace("\"review-only\"", "\"one-review\""),
        "listed more than once",
    );
    refused(
        &CLASSES.replace("reviews = 1, chosen_by", "reviews = 0, chosen_by"),
        "needs at least 1 review",
    );
    refused(
        &[
            CLASSES,
            "[[review.rule]]\nclass = \"odd\"\npaths = [\"a\"]\n",
        ]
        .concat(),
        "unknown class odd",
    );
    refused(
        &[CLASSES, NORMAL_RULE, NORMAL_RULE].concat(),
        "more than one rule",
    );
    refused(
        &[
            CLASSES,
            NORMAL_RULE,
            NORMAL_RULE.replace("normal", "careful").as_str(),
        ]
        .concat(),
        "more than one rule",
    );
    for path in ["/x", "a/../b", "*.rs", "a//b", "./a", "a\\b", "/"] {
        let rule = format!("[[review.rule]]\nclass = \"normal\"\npaths = [{path:?}]\n");
        refused(
            &[CLASSES, rule.as_str()].concat(),
            "is not a file or a folder",
        );
    }
    assert!(Table::parse("[review]\nclass = []\n").is_err());
    let flow = project_flow;
    assert_eq!(table(&["flow = \"flows/p\"\n"]), Table::builtin());
    assert_eq!(flow(CLASSES), Ok(None));
    let trailing = flow("flow = \"flows/p/\"\n");
    assert_eq!(trailing, Ok(Some("flows/p".to_owned())));
    let both = ["flow = \"flows/p\"\n", CLASSES].concat();
    assert_eq!(flow(&both), trailing);
    assert_eq!(Table::parse(&both), Ok(table(&[CLASSES])));
    let malformed = ["flow = \"x\"\n[review]\nclass = 3\n", "[review]\nx = 1\n"];
    for text in malformed {
        assert!(flow(text).is_err(), "{text}");
    }
    assert!(Table::parse("flow = \"x\"\n[review]\nclass = []\n").is_err());
    for path in ["", "/x", "a/../b", "a//b", "./a", "a\\b", "*"] {
        let error = flow(&format!("flow = {path:?}\n")).unwrap_err();
        assert!(
            error.contains("is not a file or a folder"),
            "{path}: {error}"
        );
    }
    let roles = "preset = \"coder\"\n[agents.presets.coder]\ndescription = \"C\"\n";
    let refusal = "the flow's settings may hold only preset and [agents.presets]";
    assert_eq!(only_roles(""), Ok(()));
    assert_eq!(only_roles(roles), Ok(()));
    for other in [
        "tools = [\"bash\"]\n",
        "[instructions]\nsource = \"none\"\n",
        "preset = \"coder\"\n[agents]\nmax_agents = 3\n",
        "[mcp_servers.x]\ncommand = \"y\"\n",
    ] {
        assert_eq!(only_roles(other), Err(refusal.to_owned()), "{other}");
    }
}

#[test]
fn a_careful_change_needs_its_whole_route() {
    let explicit = table(&[
        "[review]\nindependence = \"family\"\n",
        CLASSES,
        NORMAL_RULE,
        CAREFUL_RULE,
    ]);
    let table = table(&[CLASSES, NORMAL_RULE, CAREFUL_RULE]);
    assert_eq!(explicit, table);
    let full = [
        (Stage::Review, "gemini-4-neon-high"),
        (Stage::Review, "claude-opus-5-5"),
        (Stage::Signoff, "claude-fable-5-2"),
    ];
    let record_text = format!(
        "base = \"{BASE}\"\ntree = \"{TREE}\"\nauthors = [\"gpt-6.2-sol\"]\nroute = \"full\"\n\
         [[approval]]\nstage = \"review\"\nmodel = \"gemini-4-neon-high\"\n\
         [[approval]]\nstage = \"review\"\nmodel = \"claude-opus-5-5\"\n\
         [[approval]]\nstage = \"signoff\"\nmodel = \"claude-fable-5-2\"\n"
    );
    let parsed = Record::parse(&record_text).unwrap();
    assert_eq!(parsed, record(&["gpt-6.2-sol"], "full", None, &full));
    assert_eq!(
        verdict(&table, &["tools/x"], &parsed).unwrap(),
        "careful, route full: 2 reviews and a sign-off on record for tree 222222222222"
    );
    let unknown = Record::parse(&format!("{record_text}extra = 1\n")).unwrap_err();
    assert!(unknown.starts_with("unknown field `extra`"), "{unknown}");
    assert!(Record::parse(&record_text.replace("signoff", "nod")).is_err());

    let refused = |authors: &[&str], approvals: &[(Stage, &str)], wanted: &str| {
        let held = record(authors, "full", None, approvals);
        assert_eq!(verdict(&table, &["tools/x"], &held).unwrap_err(), wanted);
    };
    let sol = ["gpt-6.2-sol"];
    refused(
        &sol,
        &full[1..],
        "tools/x needs 2 reviews and a sign-off (careful, route full); this tree has 1 review and a sign-off on record",
    );
    refused(
        &sol,
        &full[..1],
        "tools/x needs 2 reviews and a sign-off (careful, route full); this tree has 1 review on record",
    );
    refused(
        &sol,
        &[
            (Stage::Review, "gemini-4-neon-high"),
            (Stage::Review, "gemini-4-neon-low"),
            (Stage::Signoff, "claude-fable-5-2"),
        ],
        "tools/x needs 2 reviews and a sign-off (careful, route full); this tree has 1 review and a sign-off on record",
    );
    refused(
        &sol,
        &full[..2],
        "tools/x needs 2 reviews and a sign-off (careful, route full); this tree has 2 reviews on record",
    );
    refused(
        &["gemini-4-neon-xhigh"],
        &full,
        "a review ran on gemini-4-neon-high, the author's model (gemini-4-neon)",
    );
    refused(&[], &full, "the record names no author model");
    refused(
        &sol,
        &[
            (Stage::Review, "claude-opus-5.5"),
            (Stage::Signoff, "claude-fable-5-2"),
        ],
        "the record names claude-opus-5.5, which the model file doesn't list",
    );
    refused(
        &["made-up"],
        &full,
        "the record names made-up, which the model file doesn't list",
    );
    let alias = [
        (Stage::Review, "claude-opus-4-5-20251101"),
        (Stage::Review, "gemini-4-neon-high"),
        (Stage::Signoff, "claude-fable-5-2"),
    ];
    assert!(verdict(&table, &["tools/x"], &record(&sol, "full", None, &alias)).is_ok());
    assert!(
        verdict(
            &table,
            &["tools/x"],
            &record(
                &["gpt-6.2-sol"],
                "full",
                None,
                &[
                    (Stage::Review, "gpt-6.2-astra"),
                    (Stage::Review, "claude-opus-5-5"),
                    (Stage::Signoff, "claude-fable-5-2"),
                    (Stage::Review, "gemini-4-neon-high"),
                ]
            )
        )
        .is_ok()
    );

    let mut elsewhere = record(&sol, "full", None, &full);
    elsewhere.base = TREE.to_owned();
    assert_eq!(
        verdict(&table, &["tools/x"], &elsewhere).unwrap_err(),
        "the record's base 222222222222 is not the reviewed base 111111111111"
    );
    let mut other = record(&sol, "full", None, &full);
    other.tree = BASE.to_owned();
    assert_eq!(
        verdict(&table, &["tools/x"], &other).unwrap_err(),
        "the record's tree 111111111111 is not this tree 222222222222"
    );
}

#[test]
fn a_shorter_route_counts_only_when_listed_and_chosen_by_an_allowed_chooser() {
    let table = table(&[CLASSES, NORMAL_RULE, CAREFUL_RULE]);
    let one = [
        (Stage::Review, "claude-opus-5-5"),
        (Stage::Signoff, "claude-fable-5-2"),
    ];
    let sol = ["gpt-6.2-sol"];
    for chooser in [Chooser::User, Chooser::Main] {
        let held = record(&sol, "one-review", Some(chooser), &one);
        assert_eq!(
            verdict(&table, &["tools/x"], &held).unwrap(),
            "careful, route one-review: 1 review and a sign-off on record for tree 222222222222"
        );
    }
    let only = record(
        &sol,
        "review-only",
        Some(Chooser::User),
        &[(Stage::Review, "claude-opus-5-5")],
    );
    assert_eq!(
        verdict(&table, &["tools/x"], &only).unwrap(),
        "careful, route review-only: 1 review on record for tree 222222222222"
    );
    let refused = |route: &str, chooser: Option<Chooser>, changed: &[&str], wanted: &str| {
        let held = record(&sol, route, chooser, &one);
        assert_eq!(verdict(&table, changed, &held).unwrap_err(), wanted);
    };
    refused(
        "review-only",
        Some(Chooser::Main),
        &["tools/x"],
        "route review-only is not allowed for careful when chosen by main",
    );
    refused(
        "one-review",
        None,
        &["tools/x"],
        "route one-review is not allowed for careful when chosen by no one",
    );
    refused(
        "made-up",
        Some(Chooser::User),
        &["tools/x"],
        "route made-up is not allowed for careful when chosen by user",
    );
    refused(
        "one-review",
        Some(Chooser::User),
        &["docs/a.md"],
        "route one-review is not allowed for normal when chosen by user",
    );
    let short = record(&sol, "one-review", Some(Chooser::User), &one[..1]);
    assert_eq!(
        verdict(&table, &["tools/x"], &short).unwrap_err(),
        "tools/x needs 1 review and a sign-off (careful, route one-review); this tree has 1 review on record"
    );
    let normal = record(&sol, "full", None, &one[..1]);
    assert_eq!(
        verdict(&table, &["docs/a.md"], &normal).unwrap(),
        "normal, route full: 1 review on record for tree 222222222222"
    );
}

#[test]
fn independence_none_leaves_models_free_text_and_counts_every_review_line() {
    let table = table(&[INDEPENDENCE_NONE, CLASSES, NORMAL_RULE, CAREFUL_RULE]);
    assert_eq!(
        table.classify(&paths(&["docs/a.md"])).describe(),
        "normal: 1 review\n  docs/a.md"
    );
    assert_eq!(
        table.classify(&paths(&["tools/x"])).describe(),
        format!("careful: 2 reviews, then a sign-off\n  tools/x\n{ROUTES_LINE}")
    );
    let check = |held: &Record| verdict(&table, &["tools/x"], held);
    let refused = |held: Record, wanted: &str| assert_eq!(check(&held).unwrap_err(), wanted);
    let passed = "careful, route full: 2 reviews and a sign-off on record for tree 222222222222";
    let neon = ["gemini-4-neon-xhigh"];
    let kin = [
        (Stage::Review, "gemini-4-neon-high"),
        (Stage::Review, "gemini-4-neon-high"),
        (Stage::Signoff, "gemini-4-neon-high"),
    ];
    assert_eq!(check(&record(&neon, "full", None, &kin)).unwrap(), passed);
    let free = [
        (Stage::Review, "made-up"),
        (Stage::Review, "made-up"),
        (Stage::Signoff, "made-up"),
    ];
    assert_eq!(
        check(&record(&["made-up"], "full", None, &free)).unwrap(),
        passed
    );
    refused(
        record(&neon, "full", None, &kin[..2]),
        "tools/x needs 2 reviews and a sign-off (careful, route full); this tree has 2 reviews on record",
    );
    refused(
        record(&[], "full", None, &kin),
        "the record names no author model",
    );
    refused(
        record(&[" "], "full", None, &kin),
        "the record names a blank model",
    );
    refused(
        record(&neon, "full", None, &[(Stage::Review, "")]),
        "the record names a blank model",
    );
    let mut other = record(&neon, "full", None, &kin);
    other.tree = BASE.to_owned();
    refused(
        other,
        "the record's tree 111111111111 is not this tree 222222222222",
    );
    refused(
        record(&neon, "made-up", Some(Chooser::User), &kin),
        "route made-up is not allowed for careful when chosen by user",
    );
}
