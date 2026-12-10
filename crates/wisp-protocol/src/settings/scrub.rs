use super::{
    AppliedChange, Dynamic, Kind, Place, ResolvedSetting, SHIPPED_ORIGIN_PREFIX, SavedEntry,
    SettingTarget, SettingValue, SettingsSnapshot, SwitchTarget, site_path,
};
use crate::names::hide_quoted_models_with;
use crate::{NOT_SHOWN, model_hidden, shown_model};

fn mask(model: &mut String, hidden: &impl Fn(&str) -> bool) {
    let shown = if hidden(model) {
        NOT_SHOWN
    } else {
        shown_model(model)
    };
    if shown != model {
        *model = shown.to_owned();
    }
}

pub fn mask_account(name: &mut String, hidden: &impl Fn(&str) -> bool) {
    if name != NOT_SHOWN && hidden(name) {
        NOT_SHOWN.clone_into(name);
    }
}

fn mask_value(kind: Kind, value: &mut SettingValue, hidden: &impl Fn(&str) -> bool) {
    if let (Kind::EndpointName, SettingValue::Text(account)) = (kind, &mut *value) {
        mask_account(account, hidden);
    }
    for model in value.model_values_mut(kind) {
        mask(model, hidden);
    }
}

fn origin(text: &mut String, hidden: &impl Fn(&str) -> bool) {
    for prefix in ["--model ", SHIPPED_ORIGIN_PREFIX, "--account "] {
        if let Some(id) = text.strip_prefix(prefix) {
            let shown = if hidden(id) {
                NOT_SHOWN
            } else if prefix != "--account " {
                shown_model(id)
            } else {
                id
            };
            if shown != id {
                *text = format!("{prefix}{shown}");
            }
            return;
        }
    }
    let masked = hide_quoted_models_with(text, &|id| model_hidden(id) || hidden(id));
    let path = masked.strip_prefix("--set ").unwrap_or(&masked);
    if site_path(path).is_some_and(|path| path.place.endpoint().is_some_and(hidden)) {
        NOT_SHOWN.clone_into(text);
    } else {
        *text = masked;
    }
}

fn scrub_rows(rows: &mut [ResolvedSetting], hidden: &impl Fn(&str) -> bool) {
    for row in rows {
        let spec = row.name.spec();
        if let Some(value) = &mut row.value {
            mask_value(spec.kind, value, hidden);
        }
        origin(&mut row.origin, hidden);
        for choice in &mut row.choices {
            match spec.dynamic {
                Some(Dynamic::Models) => mask(choice, hidden),
                Some(Dynamic::Endpoints | Dynamic::VoiceEndpoints) => mask_account(choice, hidden),
                _ => {}
            }
        }
        for under in &mut row.shadowed {
            mask_value(spec.kind, &mut under.value, hidden);
            origin(&mut under.origin, hidden);
        }
    }
}

fn hidden_place(place: &Place, hidden: &impl Fn(&str) -> bool) -> bool {
    place
        .model()
        .is_some_and(|id| model_hidden(id) || hidden(id))
        || place.endpoint().is_some_and(hidden)
}

pub fn scrubbed_settings(rows: &[ResolvedSetting]) -> Vec<ResolvedSetting> {
    let mut out = rows.to_vec();
    scrub_rows(&mut out, &|_| false);
    out
}

pub fn scrubbed(snapshot: &SettingsSnapshot) -> SettingsSnapshot {
    scrubbed_with(snapshot, |_| false)
}

pub fn scrubbed_with(
    snapshot: &SettingsSnapshot,
    hidden: impl Fn(&str) -> bool,
) -> SettingsSnapshot {
    let mut out = snapshot.clone();
    let SettingsSnapshot {
        often: _,
        answers: _,
        context,
        settings,
        saved,
        endpoints,
        models,
        file: _,
        switches,
        compaction: _,
        plugins: _,
        placed: _,
    } = &mut out;
    saved.retain(|saved| !hidden_place(&saved.path.place, &hidden));
    mask(&mut context.model, &hidden);
    mask_account(&mut context.endpoint, &hidden);
    scrub_rows(settings, &hidden);
    for saved in saved {
        match &mut saved.entry {
            SavedEntry::Value { value } => mask_value(saved.path.spec().kind, value, &hidden),
            SavedEntry::Host { host } => mask_account(host, &hidden),
            SavedEntry::Secret { .. } | SavedEntry::Other(_) => {}
        }
    }
    for model in models {
        mask(&mut model.id, &hidden);
    }
    for quote in switches {
        match &mut quote.target {
            SwitchTarget::Model(id) => mask(id, &hidden),
            SwitchTarget::Endpoint(name) => mask_account(name, &hidden),
            SwitchTarget::Pair { endpoint, model } => {
                mask_account(endpoint, &hidden);
                mask(model, &hidden);
            }
            SwitchTarget::Other(_) => {}
        }
        if let Some(pair) = &mut quote.remembered {
            mask(&mut pair.model, &hidden);
        }
    }
    for endpoint in endpoints {
        mask_account(&mut endpoint.name, &hidden);
        if let Some(host) = &mut endpoint.host {
            mask_account(host, &hidden);
        }
        for model in &mut endpoint.models {
            mask(&mut model.id, &hidden);
        }
        endpoint
            .default_model
            .iter_mut()
            .chain(&mut endpoint.voice_model)
            .for_each(|model| mask(model, &hidden));
    }
    out
}

pub fn scrub_changes(changes: &mut Vec<AppliedChange>, hidden: impl Fn(&str) -> bool) {
    changes.retain_mut(|change| {
        if let SettingTarget::Path(path) = &change.target
            && hidden_place(&path.place, &hidden)
        {
            return false;
        }
        if let Some(value) = &mut change.value {
            mask_value(change.target.spec().kind, value, &hidden);
        }
        true
    });
}

#[cfg(test)]
mod tests;
