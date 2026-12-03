use super::{
    Dynamic, Kind, ResolvedSetting, SHIPPED_ORIGIN_PREFIX, SavedEntry, SettingValue,
    SettingsSnapshot, SwitchTarget,
};
use crate::{hide_quoted_models, model_hidden, shown_model};

fn mask(model: &mut String) {
    let shown = shown_model(model);
    if shown != model {
        *model = shown.to_owned();
    }
}

fn mask_value(kind: Kind, value: &mut SettingValue) {
    for model in value.model_values_mut(kind) {
        mask(model);
    }
}

fn origin(text: &mut String) {
    for prefix in ["--model ", SHIPPED_ORIGIN_PREFIX] {
        if let Some(id) = text.strip_prefix(prefix) {
            if model_hidden(id) {
                *text = format!("{prefix}{}", shown_model(id));
            }
            return;
        }
    }
    *text = hide_quoted_models(text);
}

fn scrub_rows(rows: &mut [ResolvedSetting]) {
    for row in rows {
        let spec = row.name.spec();
        if let Some(value) = &mut row.value {
            mask_value(spec.kind, value);
        }
        origin(&mut row.origin);
        if spec.dynamic == Some(Dynamic::Models) {
            row.choices.iter_mut().for_each(mask);
        }
        for under in &mut row.shadowed {
            mask_value(spec.kind, &mut under.value);
            origin(&mut under.origin);
        }
    }
}

pub fn scrubbed_settings(rows: &[ResolvedSetting]) -> Vec<ResolvedSetting> {
    let mut out = rows.to_vec();
    scrub_rows(&mut out);
    out
}

pub fn scrubbed(snapshot: &SettingsSnapshot) -> SettingsSnapshot {
    let mut out = snapshot.clone();
    out.saved.retain(|saved| {
        !saved
            .path
            .place
            .model()
            .is_some_and(|model| model_hidden(model) && model != snapshot.context.model)
    });
    mask(&mut out.context.model);
    scrub_rows(&mut out.settings);
    for saved in &mut out.saved {
        if let Some(model) = saved.path.place.model_mut() {
            mask(model);
        }
        if let SavedEntry::Value { value } = &mut saved.entry {
            mask_value(saved.path.spec().kind, value);
        }
    }
    for model in &mut out.models {
        mask(&mut model.id);
    }
    for quote in &mut out.switches {
        if let SwitchTarget::Model(id) | SwitchTarget::Pair { model: id, .. } = &mut quote.target {
            mask(id);
        }
        if let Some(pair) = &mut quote.remembered {
            mask(&mut pair.model);
        }
    }
    for endpoint in &mut out.endpoints {
        for model in &mut endpoint.models {
            mask(&mut model.id);
        }
        endpoint
            .default_model
            .iter_mut()
            .chain(&mut endpoint.voice_model)
            .for_each(mask);
    }
    out
}

#[cfg(test)]
mod tests;
