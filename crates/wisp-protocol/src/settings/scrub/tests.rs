use crate::RequestId;
use crate::settings::{
    AccountModel, EndpointSummary, FileState, Layer, ModelEntry, Place, ResolvedSetting,
    SavedValue, SettingName, SettingValue, SettingsSnapshot, Shadowed, SitePath, SnapshotContext,
    SwitchQuote, SwitchTarget, find,
};

use super::{scrubbed, scrubbed_settings};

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
    assert_eq!(
        clean.saved[1].path.place,
        Place::Model(crate::NOT_SHOWN.to_owned())
    );
    assert_eq!(clean.saved[1].line, Some(3));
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
fn a_table_under_another_hidden_model_is_dropped_so_lines_stay_with_this_one() {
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
    let windows: Vec<Option<u64>> = once
        .saved
        .iter()
        .filter(|s| s.path.spec().name == "context_window")
        .map(|s| s.line)
        .collect();
    assert_eq!(windows, [Some(3)]);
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
