use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use wisp_plugin_api::kept_secrets::KeepRefusal;
use wisp_protocol::settings::holds_secret_word;
use wisp_protocol::{KeyProblem, Secret, check_secret, plain_variable};

static KEPT: RwLock<BTreeMap<String, Secret>> = RwLock::new(BTreeMap::new());

pub(crate) fn check_name(name: &str) -> Result<(), KeepRefusal> {
    if plain_variable(name) && holds_secret_word(name) {
        Ok(())
    } else {
        Err(KeepRefusal::BadName)
    }
}

pub(crate) fn keep(name: &str, bytes: &[u8]) -> Result<bool, KeepRefusal> {
    check_name(name)?;
    let text = std::str::from_utf8(bytes).map_err(|_| KeepRefusal::NotText)?;
    let value = check_secret(text).map_err(|problem| match problem {
        KeyProblem::Empty => KeepRefusal::Empty,
        KeyProblem::TooLong => KeepRefusal::TooLong,
        KeyProblem::ManyLines => KeepRefusal::ManyLines,
        KeyProblem::NotPrintable | KeyProblem::Control => KeepRefusal::Control,
    })?;
    crate::session::hold_entered(value);
    KEPT.write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), Secret::new(value));
    Ok(crate::session::maskable(value))
}

pub(crate) fn names() -> Vec<String> {
    let kept = KEPT.read().unwrap_or_else(PoisonError::into_inner);
    kept.keys().cloned().collect()
}

pub(crate) fn named(program: &str, args: &[String]) -> Vec<(String, String)> {
    let kept = KEPT.read().unwrap_or_else(PoisonError::into_inner);
    kept.iter()
        .filter(|(name, _)| {
            std::iter::once(program)
                .chain(args.iter().map(String::as_str))
                .any(|text| writes(text, name))
        })
        .map(|(name, value)| (name.clone(), value.expose().to_owned()))
        .collect()
}

fn continues_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn writes(text: &str, name: &str) -> bool {
    text.split('$').skip(1).any(|after| {
        let after = after.strip_prefix('{').unwrap_or(after);
        after
            .strip_prefix(name)
            .is_some_and(|rest| !rest.starts_with(continues_name))
    })
}
