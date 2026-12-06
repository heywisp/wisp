pub mod rooted;

pub fn with_antigravity_app_inputs(config: &mut crate::endpoints::ConfigFile) {
    use crate::endpoints::{
        AuthKind, EndpointConfig, EndpointName, KeyFrom, PricingMode, ProviderKind,
    };
    use crate::secrets::{StoreKind, VariableName};
    for (alias, key, url, url_env) in [
        ("ag-ring", KeyFrom::Store(StoreKind::Keyring), None, None),
        (
            "ag-file",
            KeyFrom::Store(StoreKind::File),
            Some("https://u:CANARYAGPASS@example.invalid/CANARYAGPATH"),
            None,
        ),
        (
            "ag-var",
            KeyFrom::Variable(VariableName::from_static("AG_SHOULD_NOT_READ_KEY")),
            None,
            Some(VariableName::from_static("AG_SHOULD_NOT_READ_URL")),
        ),
    ] {
        if let Some(name) = EndpointName::parse(alias) {
            config.endpoints.insert(
                name,
                EndpointConfig {
                    provider: ProviderKind::Antigravity,
                    auth: AuthKind::AntigravityApp,
                    key,
                    url: url.map(str::to_owned),
                    url_env,
                    pricing: PricingMode::None,
                    client_version: None,
                },
            );
        }
    }
}
