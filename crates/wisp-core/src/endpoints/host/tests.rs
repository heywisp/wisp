use wisp_protocol::endpoint::StoreChoice;

use super::*;

fn spec(name: &str, url: Option<&str>) -> EndpointSpec {
    EndpointSpec {
        name: name.to_owned(),
        provider: "anthropic".to_owned(),
        auth: "api_key".to_owned(),
        url: url.map(Secret::new),
        store: StoreChoice::Auto,
        default: false,
    }
}

#[test]
fn a_good_spec_passes_and_names_its_provider() {
    let key = Secret::new("sk-ant-CANARYKEY0001");
    assert_eq!(
        admit_save(&spec("work", Some("https://gw.example.com/v1")), &key),
        Ok(ProviderKind::Anthropic)
    );
}

#[test]
fn every_refusal_is_worded_without_echoing_what_was_sent() {
    let key = Secret::new("sk-ant-CANARYKEY0001");
    let cases = [
        (spec("CANARY-Name", None), key.clone()),
        (spec("env", None), key.clone()),
        (spec("work", Some("ftp://CANARYHOST/x")), key.clone()),
        (spec("work", None), Secret::new("sk-ant CANARYKEY")),
        (
            EndpointSpec {
                provider: "CANARYPROVIDER".to_owned(),
                ..spec("work", None)
            },
            key.clone(),
        ),
        (
            EndpointSpec {
                auth: "CANARYAUTH".to_owned(),
                ..spec("work", None)
            },
            key.clone(),
        ),
    ];
    for (spec, key) in cases {
        let Err(reason) = admit_save(&spec, &key) else {
            panic!("{spec:?} passed");
        };
        assert!(!reason.contains("CANARY"), "{reason}");
    }
    assert_eq!(
        admit_save(&spec("env", None), &key),
        Err("that name is reserved for the keys-file account; choose another".to_owned())
    );
}

#[test]
fn the_save_worst_case_is_probe_lock_and_keychain() {
    assert_eq!(SAVE_WORST, Duration::from_secs(22));
}

#[test]
fn auth_alias_of_names_the_alias_each_command_changes() {
    use wisp_protocol::RequestId;
    use wisp_protocol::subscription_auth::{AuthCommand, SubscriptionProvider};
    let request = RequestId(1);
    let start = |alias: Option<&str>, reauthorize| AuthCommand::Start {
        request,
        provider: SubscriptionProvider::ChatGpt,
        alias: alias.map(str::to_owned),
        reauthorize,
    };
    let plan = || "plan".to_owned();
    for (command, expected) in [
        (start(Some("plan"), true), Some((plan(), true))),
        (start(Some("plan"), false), Some((plan(), false))),
        (start(None, true), None),
        (
            crate::endpoints::testing::logout(request.0, "plan"),
            Some((plan(), true)),
        ),
        (
            AuthCommand::Reload {
                request,
                alias: plan(),
            },
            Some((plan(), false)),
        ),
        (
            AuthCommand::Status {
                request,
                alias: Some(plan()),
            },
            None,
        ),
        (
            AuthCommand::Finish {
                request,
                login: request,
                response: None,
                alias: Some(plan()),
            },
            None,
        ),
    ] {
        assert_eq!(auth_alias_of(&command), expected);
    }
}

#[test]
fn oauth_only_subscriptions_are_refused_in_check_spec_with_their_login_hint() {
    let key = Secret::new("AIzaCANARY_gemini_key_with_underscre_1");
    assert_eq!(
        check_spec(
            &EndpointSpec {
                provider: "gemini".to_owned(),
                auth: "api_key".to_owned(),
                ..spec("gemini-api", None)
            },
            &key,
        ),
        Ok(ProviderKind::Gemini)
    );
    assert_eq!(
        check_spec(
            &EndpointSpec {
                provider: "gemini".to_owned(),
                auth: "antigravity_subscription".to_owned(),
                ..spec("antigravity", None)
            },
            &key,
        ),
        if crate::endpoints::ANTIGRAVITY_DIRECT {
            Err("Antigravity subscription sign-in uses wisp login antigravity".to_owned())
        } else {
            Err(crate::endpoints::ANTIGRAVITY_DIRECT_OFF.to_owned())
        }
    );
    assert_eq!(
        check_spec(
            &EndpointSpec {
                provider: "openai".to_owned(),
                auth: "chatgpt_subscription".to_owned(),
                ..spec("chatgpt", None)
            },
            &key,
        ),
        Err("ChatGPT subscription sign-in uses wisp login chatgpt".to_owned())
    );
    use wisp_protocol::settings::{endpoint_allows_field as allows, find, listed};
    let clause = |p: ProviderKind| {
        let ok = |a: &AuthKind| auth_for(p, a.as_str()).ok().map(AuthKind::as_str);
        let xs: Vec<_> = p.auths().iter().filter_map(ok).collect();
        allows(p.as_str(), names::AUTH).then(|| format!("{} for {}", listed(&xs, "or"), p.title()))
    };
    let mut cs: Vec<_> = ProviderKind::ALL.into_iter().filter_map(clause).collect();
    let last = cs.pop().unwrap();
    let want = format!("How the account signs in: {}, and {last},", cs.join(", "));
    assert!(find(names::AUTH).unwrap().help.starts_with(&want));
}

#[cfg(unix)]
#[test]
fn antigravity_spec_and_edit_refuse_extra_fields_and_wrong_auth_before_key_checks() {
    let bad_key = Secret::new("bad CANARY key");
    for (name, provider, auth, url, expected) in [
        (
            "work",
            "anthropic",
            "antigravity_app",
            None,
            "Anthropic takes its key as one of: api_key, bearer, anthropic_subscription",
        ),
        (
            "ag",
            "antigravity",
            "api_key",
            None,
            "Antigravity takes its key as one of: antigravity_app",
        ),
        (
            "ag",
            "antigravity",
            "antigravity_app",
            Some("ftp://bad"),
            "ag: an Antigravity account takes only provider, auth and mark; remove key_store.",
        ),
    ] {
        let entry = EndpointSpec {
            provider: provider.to_owned(),
            auth: auth.to_owned(),
            ..spec(name, url)
        };
        assert_eq!(check_spec(&entry, &bad_key), Err(expected.to_owned()));
    }
    let var = |v| {
        Some(VariableEdit::Set(
            wisp_protocol::VariableName::parse(v).unwrap(),
        ))
    };
    let ag = |set: &dyn Fn(&mut EndpointEdit)| {
        let mut edit = EndpointEdit {
            provider: Some("antigravity".to_owned()),
            auth: Some("antigravity_app".to_owned()),
            ..EndpointEdit::default()
        };
        set(&mut edit);
        edit
    };
    let field_err =
        |f| format!("ag: an Antigravity account takes only provider, auth and mark; remove {f}.");
    for (edit, store, expected) in [
        (
            ag(&|e| e.key_env = var("AG_KEY")),
            None,
            field_err("key_env"),
        ),
        (ag(&|_| {}), Some(StoreChoice::File), field_err("key_store")),
        (
            ag(&|e| e.key = Some(bad_key.clone())),
            None,
            field_err("key_store"),
        ),
        (
            ag(&|e| e.url = Some(UrlEdit::Set(Secret::new("ftp://bad")))),
            None,
            field_err("url"),
        ),
        (
            ag(&|e| e.url_env = var("AG_URL")),
            None,
            field_err("url_env"),
        ),
    ] {
        assert_eq!(check_edit("ag", &edit, store), Err(expected));
    }
    let app = |url: Option<&str>, store| {
        let entry = EndpointSpec {
            provider: "antigravity".to_owned(),
            auth: "antigravity_app".to_owned(),
            store,
            ..spec("ag", url)
        };
        check_spec(&entry, &Secret::default())
    };
    assert_eq!(app(None, StoreChoice::Auto), Ok(ProviderKind::Antigravity));
    assert_eq!(
        app(Some("https://example.invalid"), StoreChoice::Auto),
        Err(field_err("url"))
    );
    assert_eq!(app(None, StoreChoice::File), Err(field_err("key_store")));
    assert_eq!(
        check_spec(&spec("work", None), &Secret::default()),
        Err("That key is empty.".to_owned())
    );
    let wrong = EndpointEdit {
        provider: Some("openai".to_owned()),
        auth: Some("antigravity_app".to_owned()),
        key: Some(bad_key),
        ..EndpointEdit::default()
    };
    assert_eq!(
        check_edit("work", &wrong, None),
        Err("OpenAI takes its key as one of: api_key, chatgpt_subscription".to_owned())
    );
    let (mut one, chk) = (wrong, |e: &EndpointEdit| check_edit("work", e, None));
    (one.provider, one.url_env) = (None, var("AG_URL"));
    one.url = Some(UrlEdit::Set(Secret::new("ftp://bad")));
    assert!(chk(&one).is_ok());
    one.auth = None;
    assert_eq!(chk(&one), Err(NOT_HTTP.to_owned()));
    one.url = Some(UrlEdit::ProviderDefault);
    assert!(!chk(&one).unwrap_err().contains("url_env"));
    one.key = None;
    assert!(chk(&one).unwrap_err().contains("two sources"));
    one.provider = Some("antigravity".into());
    assert!(chk(&one).is_ok());
    let sub = "antigravity_subscription";
    assert!(auth_for(ProviderKind::Anthropic, sub).is_err_and(|e| e.contains("Anthropic")));
}
