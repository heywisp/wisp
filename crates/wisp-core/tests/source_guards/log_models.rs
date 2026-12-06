use super::tokens::{is, tokens};

#[test]
fn log_model_fields_are_withheld() {
    let source = concat!(
        include_str!("../../src/session/redaction.rs"),
        include_str!("../../src/session/redaction/shown.rs"),
    );
    let fields = [
        "model",
        "default_model",
        "voice_model",
        "account_bound",
        "limit_reached",
        "model_limit",
    ];
    let tokens = tokens(source);
    let mut checked = 0;
    for (at, arm) in tokens.windows(4).enumerate() {
        if !is(&arm[0], "}") || !is(&arm[1], "=") || !is(&arm[2], ">") || !is(&arm[3], "[") {
            continue;
        }
        let start = tokens[..at].iter().rposition(|t| is(t, "{")).unwrap();
        let end = at + 4 + tokens[at + 4..].iter().position(|t| is(t, "]")).unwrap();
        let models = if is(&tokens[end + 1], "models") {
            tokens[end + 3..].split(|t| is(t, "]")).next().unwrap()
        } else {
            &[]
        };
        for field in tokens[start + 1..at].split(|t| is(t, ",")) {
            let Some(name) = field.first().filter(|t| fields.contains(&t.text.as_str())) else {
                continue;
            };
            let binding = field.get(2).unwrap_or(name);
            assert!(
                !is(binding, "_") && models.iter().any(|t| is(t, &binding.text)),
                "line {}: {} must be bound and listed in models",
                name.line,
                name.text
            );
            checked += 1;
        }
    }
    assert!(checked >= 20, "only {checked} model fields found");
}

#[test]
fn the_setting_model_value_mapping_is_defined_once() {
    let sources = [
        include_str!("../../src/session/redaction.rs"),
        include_str!("../../../wisp-protocol/src/names.rs"),
        include_str!("../../../wisp-protocol/src/settings/scrub.rs"),
        include_str!("../../../wisp-protocol/src/settings/value.rs"),
    ];
    for kind in ["ModelId", "ModelIds"] {
        let matches = sources
            .iter()
            .flat_map(|source| source.lines())
            .filter(|line| {
                line.contains(&format!("Kind::{kind},")) && line.contains("SettingValue::")
            })
            .count();
        assert_eq!(matches, 1, "{kind} must have one model value projection");
    }
}
