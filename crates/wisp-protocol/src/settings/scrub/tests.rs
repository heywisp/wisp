use crate::settings::{
    AccountModel, AppliedChange, EndpointSummary, FileState, Layer, ModelEntry, Place,
    ResolvedSetting, SavedEntry, SavedValue, SettingName, SettingValue, SettingsSnapshot, Shadowed,
    SitePath, SnapshotContext, SwitchQuote, SwitchTarget, find,
};
use crate::{NOT_SHOWN, RequestId};

use super::{scrub_changes, scrubbed, scrubbed_settings, scrubbed_with};

const KEY: &str = "sk-ant-api03-CANARYMODEL0000";

fn snapshot() -> SettingsSnapshot {
    let model = find("model").unwrap();
    let window = find("context_window").unwrap();
    SettingsSnapshot {
        often: Vec::new(),
        answers: RequestId(1),
        context: SnapshotContext {
            endpoint: "manifest".to_owned(),
            model: KEY.to_owned(),
            agent: None,
            max_tokens: 0,
            window: None,
            room: None,
            cache_ttl: None,
        },
        settings: vec![ResolvedSetting {
            name: SettingName::of(model),
            value: Some(SettingValue::Text(KEY.to_owned())),
            layer: Layer::Flag,
            origin: format!("--model {KEY}"),
            shadowed: vec![Shadowed {
                layer: Layer::Config,
                value: SettingValue::Text(KEY.to_owned()),
                origin: "model".to_owned(),
            }],
            choices: vec![KEY.to_owned(), "claude-opus-5-5".to_owned()],
            applies: true,
        }],
        saved: vec![
            SavedValue::of(
                SitePath::new(Place::Global, model),
                SettingValue::Text(KEY.to_owned()),
                Some(1),
            ),
            SavedValue::of(
                SitePath::new(Place::Model(KEY.to_owned()), window),
                SettingValue::Tokens(300_000),
                Some(3),
            ),
        ],
        endpoints: Vec::new(),
        models: vec![ModelEntry {
            id: KEY.to_owned(),
            shipped: false,
            configured: true,
            context_window: None,
            listed: None,
            provider: None,
        }],
        file: FileState::Missing,
        switches: vec![
            SwitchQuote {
                target: SwitchTarget::Model(KEY.to_owned()),
                consequence: None,
                retry_compaction: None,
                remembered: Some(crate::settings::Remembered {
                    model: KEY.into(),
                    effort: crate::Effort::High,
                }),
            },
            SwitchQuote {
                target: SwitchTarget::Pair {
                    endpoint: "work".into(),
                    model: KEY.into(),
                },
                consequence: None,
                retry_compaction: None,
                remembered: None,
            },
        ],
        compaction: None,
        plugins: Vec::new(),
        placed: Vec::new(),
    }
}

#[test]
fn a_key_shaped_model_is_taken_out_of_every_part_of_the_snapshot() {
    let raw = snapshot();
    assert!(format!("{raw:?}").contains("CANARY"));
    let clean = scrubbed(&raw);
    let text = format!("{clean:?}");
    assert!(!text.contains("CANARY"), "{text}");
    assert_eq!(clean.context.model, crate::NOT_SHOWN);
    assert_eq!(
        clean.settings[0].value,
        Some(SettingValue::Text(crate::NOT_SHOWN.to_owned()))
    );
    assert_eq!(clean.settings[0].choices[1], "claude-opus-5-5");
    assert_eq!(clean.saved.len(), 1);
    assert_eq!(clean.saved[0].path.place, Place::Global);
}

#[test]
fn a_snapshot_without_a_hidden_model_is_kept_as_it_is() {
    let mut raw = snapshot();
    raw.context.model = "claude-opus-5-5".to_owned();
    raw.settings.clear();
    raw.saved.clear();
    raw.models.clear();
    raw.switches.clear();
    assert_eq!(scrubbed(&raw), raw);
}

#[test]
fn a_second_scrub_changes_nothing_and_never_names_a_placeholder_as_no_model_id() {
    let mut given = snapshot();
    given.settings[0].shadowed[0].origin = format!("models.\"{KEY}\".context_window");
    let once = scrubbed(&given);
    assert_eq!(scrubbed(&once), once);
    let text = format!("{once:?}");
    assert!(!text.contains(crate::NOT_A_MODEL_ID), "{text}");
    assert_eq!(
        once.settings[0].shadowed[0].origin,
        "models.\"MODEL\".context_window"
    );
    assert_eq!(once.context.model, crate::NOT_SHOWN);
}

#[test]
fn tables_under_both_current_and_other_hidden_models_are_dropped() {
    const OTHER: &str = "sk-ant-api03-OTHERCANARY0000";
    let window = find("context_window").unwrap();
    let mut given = snapshot();
    given.saved.insert(
        0,
        SavedValue::of(
            SitePath::new(Place::Model(OTHER.to_owned()), window),
            SettingValue::Tokens(200_000),
            Some(1),
        ),
    );
    let once = scrubbed(&given);
    assert_eq!(once.saved.len(), 1);
    assert_eq!(once.saved[0].line, Some(1));
    assert!(!format!("{once:?}").contains(OTHER));
    assert_eq!(scrubbed(&once), once);
}

#[test]
fn plugin_settings_hide_model_values_and_their_shadowed_values() {
    let rows = scrubbed_settings(&snapshot().settings);
    assert_eq!(
        rows[0].value,
        Some(SettingValue::Text(crate::NOT_SHOWN.into()))
    );
    assert_eq!(
        rows[0].shadowed[0].value,
        SettingValue::Text(crate::NOT_SHOWN.into())
    );
}

#[test]
fn overlapping_ids_are_masked_in_full_in_values_origins_and_choices() {
    let mut raw = snapshot();
    let longer = format!("{KEY}/CANARYTAIL1234");
    let alias = find("aliases").unwrap();
    let mut row = raw.settings[0].clone();
    row.value = Some(SettingValue::Text(longer.clone()));
    row.origin = format!("--model {longer}");
    row.choices.push(longer.clone());
    row.shadowed[0].origin = format!("endpoints.manifest.models.\"{longer}\".context_window");
    row.shadowed.push(Shadowed {
        layer: Layer::Shipped,
        value: SettingValue::Text(longer.clone()),
        origin: crate::settings::shipped_origin(&longer),
    });
    raw.settings[0] = row;
    raw.saved.push(SavedValue::of(
        SitePath::new(Place::Model("claude-opus-5-5".into()), alias),
        SettingValue::List(vec![KEY.into(), longer]),
        Some(5),
    ));
    let published = scrubbed(&raw);
    let menu = scrubbed_settings(&raw.settings);
    assert_eq!(&published.settings, &menu);
    assert!(
        !format!("{published:?}").contains("CANARY"),
        "{published:?}"
    );
    assert_eq!(menu[0].origin, format!("--model {}", crate::NOT_SHOWN));
    assert_eq!(
        menu[0].shadowed[1].origin,
        crate::settings::shipped_origin(crate::NOT_SHOWN)
    );
    assert_eq!(
        menu[0].shadowed[0].origin,
        "endpoints.manifest.models.\"MODEL\".context_window"
    );
}

#[test]
fn an_account_named_like_a_model_is_preserved_in_snapshots_and_menus() {
    const MODEL: &str = "CANARYTEAM2026";
    const ACCOUNT: &str = "canaryteam2026-prod";
    let mut raw = snapshot();
    let spec = find("endpoint").unwrap();
    raw.context.endpoint = ACCOUNT.into();
    raw.settings[0].choices.push(MODEL.into());
    raw.settings[0].shadowed[0].origin =
        format!("endpoints.{ACCOUNT}.models.\"{MODEL}\".context_window");
    let mut account = raw.settings[0].clone();
    account.name = SettingName::of(spec);
    account.value = Some(SettingValue::Text(ACCOUNT.into()));
    account.origin = format!("--account {ACCOUNT}");
    account.choices = vec![ACCOUNT.into(), MODEL.to_ascii_lowercase()];
    account.shadowed[0].value = SettingValue::Text(MODEL.to_ascii_lowercase());
    account.shadowed[0].origin = format!("endpoints.{ACCOUNT}.name");
    raw.settings.push(account.clone());
    raw.endpoints.push(EndpointSummary {
        name: ACCOUNT.into(),
        unavailable: Some(format!("{ACCOUNT} is unavailable")),
        models: vec![AccountModel {
            id: MODEL.into(),
            listed: Some(0),
            caps: None,
        }],
        default_model: Some(MODEL.into()),
        voice_model: Some(MODEL.into()),
        ..EndpointSummary::default()
    });
    let saved = SavedValue::of(
        SitePath::global(spec),
        SettingValue::Text(ACCOUNT.into()),
        Some(7),
    );
    raw.saved.push(saved.clone());
    let published = scrubbed(&raw);
    let menu = scrubbed_settings(&raw.settings);
    assert_eq!(published.context.endpoint, ACCOUNT);
    assert_eq!(published.settings[1], account);
    assert_eq!(menu[1], account);
    assert_eq!(published.saved.last(), Some(&saved));
    let endpoint = &published.endpoints[0];
    assert_eq!(endpoint.name, ACCOUNT);
    assert_eq!(endpoint.unavailable, raw.endpoints[0].unavailable);
    assert_eq!(endpoint.models[0].id, crate::NOT_SHOWN);
    assert_eq!(endpoint.default_model.as_deref(), Some(crate::NOT_SHOWN));
    assert_eq!(endpoint.voice_model.as_deref(), Some(crate::NOT_SHOWN));
    assert_eq!(
        menu[0].shadowed[0].origin,
        format!("endpoints.{ACCOUNT}.models.\"MODEL\".context_window")
    );
}

#[test]
fn held_names_leave_settings_values_sources_saved_rows_and_accounts() {
    let held = |name: &str| name.contains("holdq") || name.contains("CANARYheldmodelname");
    let model = "nightly-CANARYheldmodelname";
    let account = "work-holdq-east";
    let mut raw = snapshot();
    raw.context.endpoint = account.into();
    raw.context.model = model.into();
    let window = find("context_window").unwrap();
    let model_path = SitePath::new(Place::Model(model.into()), window);
    let pair_path = SitePath::new(
        Place::EndpointModel {
            endpoint: account.into(),
            model: model.into(),
        },
        window,
    );
    raw.settings[0].origin = format!("--model {model}");
    raw.settings[0].value = Some(SettingValue::Text(model.into()));
    raw.settings[0].choices[0] = model.into();
    raw.settings[0].shadowed[0].origin = model_path.to_string();
    let mut row = raw.settings[0].clone();
    row.name = SettingName::of(find("voice.endpoint").unwrap());
    row.value = Some(SettingValue::Text(account.into()));
    row.choices = vec![account.into(), "public".into()];
    row.origin = format!("--account {account}");
    row.shadowed[0].origin = format!("--set {pair_path}");
    raw.settings.push(row);
    raw.saved.push(SavedValue::of(
        model_path,
        SettingValue::Tokens(100_000),
        None,
    ));
    raw.saved.push(SavedValue::of(
        pair_path,
        SettingValue::Tokens(100_000),
        None,
    ));
    raw.saved.push(SavedValue {
        path: super::site_path("endpoints.public.url").unwrap(),
        entry: SavedEntry::Host {
            host: "holdq.example.invalid".into(),
        },
        line: None,
    });
    raw.endpoints.push(EndpointSummary {
        name: account.into(),
        models: vec![AccountModel {
            id: model.into(),
            listed: None,
            caps: None,
        }],
        ..EndpointSummary::default()
    });
    raw.switches[1].target = SwitchTarget::Pair {
        endpoint: account.into(),
        model: model.into(),
    };
    let shown = scrubbed_with(&raw, held);
    assert!(!held(&serde_json::to_string(&shown).unwrap()));
    assert_eq!(shown.context.endpoint, NOT_SHOWN);
    assert_eq!(shown.context.model, NOT_SHOWN);
    assert_eq!(shown.settings[0].origin, format!("--model {NOT_SHOWN}"));
    assert_eq!(
        shown.settings[0].shadowed[0].origin,
        "models.\"MODEL\".context_window"
    );
    assert_eq!(shown.settings[1].origin, format!("--account {NOT_SHOWN}"));
    assert_eq!(shown.settings[1].shadowed[0].origin, NOT_SHOWN);
    assert_eq!(shown.settings[1].choices, [NOT_SHOWN, "public"]);
    assert_eq!(shown.saved.len(), 2);
    assert_eq!(
        shown.saved[1].entry,
        SavedEntry::Host {
            host: NOT_SHOWN.into()
        }
    );
    assert_eq!(shown.endpoints[0].name, NOT_SHOWN);
    assert_eq!(
        shown.switches[1].target,
        SwitchTarget::Pair {
            endpoint: NOT_SHOWN.into(),
            model: NOT_SHOWN.into()
        }
    );
    assert_eq!(scrubbed_with(&shown, held), shown);
}

#[test]
fn scrubbed_snapshots_round_trip_through_json() {
    let raw = snapshot();
    for clean in [
        scrubbed(&raw),
        scrubbed_with(&raw, |name| name == "manifest"),
    ] {
        let encoded = serde_json::to_string(&clean).unwrap();
        assert_eq!(
            serde_json::from_str::<SettingsSnapshot>(&encoded).unwrap(),
            clean
        );
    }
}

#[test]
fn changes_drop_hidden_paths_and_mask_names_in_values() {
    let mut changes: Vec<AppliedChange> = serde_json::from_value(serde_json::json!([
        {"target":{"path":"models.\"nightly-holdq\".context_window"},"layer":"config","when":"next_turn"},
        {"target":{"path":"endpoints.work-holdq.models.\"public-model\".context_window"},"layer":"config","when":"next_turn"},
        {"target":{"name":"model"},"layer":"session","when":"next_turn",
            "value":{"kind":"text","text":"nightly-holdq"}},
        {"target":{"name":"endpoint"},"layer":"session","when":"next_turn",
            "value":{"kind":"text","text":"work-holdq"}}
    ])).unwrap();
    let clean_target = changes[2].target.clone();
    scrub_changes(&mut changes, |name| name.contains("holdq"));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].target, clean_target);
    assert!(
        changes
            .iter()
            .all(|change| change.value == Some(SettingValue::Text(NOT_SHOWN.into())))
    );
}
