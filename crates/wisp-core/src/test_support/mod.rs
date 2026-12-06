pub mod rooted;

pub fn antigravity_entry() -> crate::endpoints::EndpointConfig {
    use crate::endpoints::{AuthKind, EndpointConfig, KeyFrom, PricingMode, ProviderKind};
    EndpointConfig {
        provider: ProviderKind::Antigravity,
        auth: AuthKind::AntigravityApp,
        key: KeyFrom::Store(crate::secrets::StoreKind::File),
        url: None,
        url_env: None,
        pricing: PricingMode::List,
        client_version: None,
    }
}

pub fn with_antigravity_app_inputs(config: &mut crate::endpoints::ConfigFile) {
    use crate::endpoints::{EndpointConfig, EndpointName, KeyFrom, PricingMode};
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
                    key,
                    url: url.map(str::to_owned),
                    url_env,
                    pricing: PricingMode::None,
                    ..antigravity_entry()
                },
            );
        }
    }
}
