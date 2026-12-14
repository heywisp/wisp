use std::time::{Duration, Instant};

use wisp_core::endpoints::{ConfigFile, PathShown};
use wisp_core::secrets::detect::Backend;
use wisp_core::secrets::keyring::{BackendError, MemoryKeyring, MemoryMode, account, encode};
use wisp_core::secrets::{StoreId, Stored, StoredRecord};
use wisp_protocol::Secret;

use super::*;

const ID: &str = "0123456789abcdef";

fn auto(backend: Detected, store: Option<KeyringStore>) -> Keychain {
    Keychain::assemble(
        KeychainChoice {
            setting: KeychainSetting::Auto,
            origin: None,
        },
        backend,
        false,
        store,
    )
}

fn available() -> Detected {
    Detected::Available {
        backend: Backend::SecretService,
        down: None,
    }
}

fn config(text: &str) -> ConfigFile {
    ConfigFile::parse(
        std::path::Path::new("config.toml"),
        PathShown::Default,
        text,
    )
    .unwrap()
}

fn two_keychain_endpoints() -> ConfigFile {
    let mut cfg = config(&format!(
        "store_id = \"{ID}\"\ndefault = \"main\"\n\n[endpoints.main]\nauth = \"api_key\"\nkey_store = \"keyring\"\n\n[endpoints.side]\nauth = \"api_key\"\nkey_store = \"keyring\"\n\n[endpoints.file]\nauth = \"api_key\"\nkey_store = \"file\"\n"
    ));
    wisp_core::test_support::with_antigravity_app_inputs(&mut cfg);
    cfg
}

fn put(memory: &MemoryKeyring, name: &str, key: &str) {
    let id = StoreId::parse(ID).unwrap();
    let stored = Stored {
        record: StoredRecord::Key {
            key: Secret::new(key),
            url: None,
        },
        owner: None,
    };
    memory.insert(
        &account(&id, &EndpointName::parse(name).unwrap()),
        &encode(&stored),
    );
}

#[test]
fn the_doctor_row_for_each_state() {
    assert_eq!(Keychain::off().row(0, None), "off (WISP_KEYCHAIN)");
    let wsl = auto(
        Detected::Absent {
            why: NoKeychain::Wsl,
        },
        None,
    );
    assert_eq!(
        wsl.row(0, None),
        "none (WSL); variables and keys files are read"
    );
    let no_service = auto(
        Detected::Absent {
            why: NoKeychain::NoSecretService,
        },
        None,
    );
    assert_eq!(
        no_service.row(0, None),
        "none (no Secret Service on the session bus); variables and keys files are read"
    );
    let memory = MemoryKeyring::new();
    let working = auto(available(), Some(memory.store(Duration::from_secs(30))));
    assert_eq!(
        working.row(1, None),
        "Secret Service (keychain = auto), 1 key"
    );
    assert_eq!(
        working.row(2, None),
        "Secret Service (keychain = auto), 2 keys"
    );
    assert_eq!(
        working.row(0, Some(&KeyringError::Locked)),
        "Secret Service (keychain = auto), locked"
    );
    let silent = auto(
        available(),
        Some(
            memory
                .store(Duration::from_secs(30))
                .down_from_start(KeyringError::BusSilent),
        ),
    );
    assert_eq!(
        silent.row(0, None),
        "Secret Service (keychain = auto), didn't answer"
    );
    memory.set_mode(MemoryMode::Unopenable);
    let store = memory.store(Duration::from_secs(30));
    let id = StoreId::parse(ID).unwrap();
    let _ = store.read(&id, &EndpointName::parse("a").unwrap(), Budget::Start);
    assert_eq!(
        auto(available(), Some(store)).row(0, None),
        "Secret Service (keychain = auto), not running"
    );
    let unread = Keychain::assemble(
        KeychainChoice {
            setting: KeychainSetting::Auto,
            origin: None,
        },
        available(),
        true,
        None,
    );
    assert_eq!(
        unread.row(0, None),
        "Secret Service (keychain = auto; config.toml doesn't parse, so its setting wasn't read)"
    );
}

#[test]
fn the_start_endpoint_gets_the_deadline_and_the_rest_the_short_budget() {
    let memory = MemoryKeyring::new();
    put(&memory, "main", "k-main");
    put(&memory, "side", "k-side");
    put(&memory, "ag-ring", "k-ag");
    let keychain = auto(available(), Some(memory.store(Duration::from_secs(30))));
    let cfg = two_keychain_endpoints();
    let found = keychain.prefetch(&cfg, cfg.default.as_ref(), true);
    assert_eq!(
        found.len(),
        2,
        "file endpoints aren't read from the keychain"
    );
    let ag = EndpointName::parse("ag-ring").unwrap();
    assert!(!found.contains_key(&ag));
    assert_eq!(keychain.prefetch(&cfg, None, false).len(), 2);
    assert!(found.values().all(|r| matches!(r, Ok(Some(_)))));

    let side = EndpointName::parse("side").unwrap();
    let main = cfg.default.clone().unwrap();
    let mut keychain = keychain;
    let order = |k: &Keychain| k.reads(&cfg, Some(&side), true).collect::<Vec<_>>();
    assert_eq!(order(&keychain)[0], (side.clone(), Budget::Start));
    keychain.sweep = true;
    assert_eq!(
        order(&keychain),
        [(side.clone(), Budget::Sweep), (main.clone(), Budget::Sweep)]
    );
    assert_eq!(
        keychain.reads(&cfg, None, false).collect::<Vec<_>>(),
        [(main, Budget::Short), (side, Budget::Short)]
    );
    let memory = MemoryKeyring::new();
    memory.set_mode(MemoryMode::Hanging);
    let keychain = auto(available(), Some(memory.store(Duration::from_secs(30))));
    let started = Instant::now();
    let found = keychain.prefetch(&cfg, EndpointName::parse("file").as_ref(), true);
    let spent = started.elapsed();
    assert!(
        spent < Duration::from_secs(4),
        "the rest stop after the first timeout: {spent:?}"
    );
    assert!(found.values().all(|r| *r == Err(KeyringError::TimedOut)));
    assert_eq!(memory.state().calls, 1);
    let memory = MemoryKeyring::new();
    memory.set_mode(MemoryMode::Failing(BackendError::NoStorageAccess));
    let keychain = auto(available(), Some(memory.store(Duration::from_secs(30))));
    let found = keychain.prefetch(&cfg, None, true);
    assert!(found.values().all(|r| *r == Err(KeyringError::Locked)));
    assert_eq!(memory.state().calls, 1, "a lock isn't asked about twice");
}

#[test]
fn a_cached_account_still_answers_after_the_first_failure() {
    let cfg = two_keychain_endpoints();
    let id = StoreId::parse(ID).unwrap();
    let [main, side] = ["main", "side"].map(|n| EndpointName::parse(n).unwrap());
    for mode in [
        MemoryMode::Hanging,
        MemoryMode::Failing(BackendError::NoStorageAccess),
    ] {
        let memory = MemoryKeyring::new();
        put(&memory, "side", "k-side");
        let keychain = auto(available(), Some(memory.store(Duration::from_secs(30))));
        assert!(keychain.budgeted(Budget::Short).read(&id, &side).is_ok());
        memory.set_mode(mode);
        let found = keychain.prefetch(&cfg, None, false);
        assert!(found[&main].is_err());
        assert!(matches!(found[&side], Ok(Some(_))));
        assert_eq!(memory.state().calls, 2, "side once, then main once");
    }
}

#[test]
fn a_late_unlock_retries_only_the_demanded_slot() {
    use crate::endpoints::{Flags, Sources};
    let memory = MemoryKeyring::new();
    put(&memory, "side", "CANARY-side");
    memory.set_mode(MemoryMode::Locked);
    let mut keychain = auto(available(), Some(memory.store(Duration::ZERO)));
    keychain.sweep = true;
    let flags = Flags {
        keychain: &keychain,
        env_file: None,
        config: None,
        endpoint: None,
        set: &[],
    };
    let mut sources = Sources::load(&flags, None, None);
    let cfg = two_keychain_endpoints();
    let found = keychain.prefetch(&cfg, None, true);
    sources.secrets = sources.secrets.with_keyring(found);
    sources.config = Ok(Some(cfg));
    let side = EndpointName::parse("side").unwrap();
    let main = EndpointName::parse("main").unwrap();
    sources.lead = Some(main.clone());
    keychain.retry(&mut sources, None, None);
    assert_eq!(memory.state().calls, 0);
    memory.set_mode(MemoryMode::Working);
    keychain.retry(&mut sources, Some("side"), Some(&main));
    assert!(matches!(
        sources.secrets.keyring_records()[&side],
        Ok(Some(_))
    ));
    assert!(sources.secrets.timed_out(&main));
    assert_eq!(memory.state().calls, 1);
}

#[test]
fn under_off_nothing_is_read_and_every_keychain_endpoint_says_why() {
    let found = Keychain::off().prefetch(&two_keychain_endpoints(), None, true);
    assert_eq!(found.len(), 2);
    for result in found.values() {
        assert_eq!(
            *result,
            Err(KeyringError::Off {
                origin: "WISP_KEYCHAIN".to_owned()
            })
        );
    }
}

#[test]
fn the_config_setting_is_read_only_from_a_config_that_parses() {
    assert!(matches!(config_setting(Err(())), ConfigSetting::Unread));
    let with = config("keychain = \"off\"\n");
    assert!(matches!(
        config_setting(Ok(Some(&with))),
        ConfigSetting::Read(Some(KeychainSetting::Off))
    ));
    assert!(matches!(
        config_setting(Ok(None)),
        ConfigSetting::Read(None)
    ));
}

#[test]
fn the_note_for_a_machine_without_a_keychain() {
    let wsl = auto(
        Detected::Absent {
            why: NoKeychain::Wsl,
        },
        None,
    );
    assert_eq!(
        wsl.absent_note("~/.config/wisp/credentials.json")
            .as_deref(),
        Some(
            "Under WSL, Wisp keeps keys in ~/.config/wisp/credentials.json, readable only by you. --store keyring or keychain = \"on\" uses a keychain instead."
        )
    );
    assert!(Keychain::off().absent_note("x").is_none());
    assert!(auto(available(), None).absent_note("x").is_none());
}

#[test]
fn an_exported_provider_key_takes_the_long_budget_from_the_default() {
    let memory = MemoryKeyring::new();
    memory.set_mode(MemoryMode::Hanging);
    let keychain = auto(available(), Some(memory.store(Duration::from_secs(30))));
    let started = Instant::now();
    let cfg = two_keychain_endpoints();
    let lead = Keychain::lead(&cfg, None, true);
    let found = keychain.prefetch(&cfg, lead.as_ref(), true);
    let spent = started.elapsed();
    assert!(spent < Duration::from_secs(4), "{spent:?}");
    assert!(found.values().all(|r| *r == Err(KeyringError::TimedOut)));
}
