use std::path::Path;
use std::sync::Arc;

use wisp_core::agents::Presets;
use wisp_core::endpoints::ConfigFile;
use wisp_core::instructions::flow::{FlowFiles, FlowPlace, SETTINGS_FILE};
use wisp_core::settings::{Given, START_ORIGIN};
use wisp_protocol::settings::{Kind, Place, SettingValue, Target, names};

pub fn package(
    folder: &Path,
    label: &Path,
) -> Result<(Vec<Given>, Presets, Arc<FlowPlace>), String> {
    if !FlowPlace::is_label(label) {
        return Err("the flow label must be relative".to_owned());
    }
    let mut flow = FlowPlace {
        folder: folder.to_owned(),
        label: label.to_owned(),
        tracked: None,
        private: None,
        voice: None,
    };
    let shown = flow.settings_label();
    let text = FlowFiles(&flow)
        .read_text(&folder.join(SETTINGS_FILE))
        .map_err(|e| format!("{}: {e}", shown.display()))?;
    let file = ConfigFile::parse_flow(&flow, &text).map_err(|e| e.to_string())?;
    let accounts = file
        .settings
        .iter()
        .any(|(at, _)| at.spec().kind == Kind::EndpointName);
    if accounts
        || file.default.is_some()
        || !file.endpoints.is_empty()
        || !file.refused.is_empty()
        || file.env.is_some()
    {
        return Err("the flow's settings can't hold accounts".to_owned());
    }
    let mut flags = Vec::new();
    for (at, saved) in file
        .settings
        .iter()
        .filter(|(at, _)| matches!(at.place, Place::Global))
    {
        let spec = at.spec();
        let mut origin = START_ORIGIN.to_owned();
        let mut value = saved.value.clone();
        if spec.name == names::VOICE_INSTRUCTIONS
            && let SettingValue::Text(written) = &saved.value
        {
            let path = flow
                .path(written)
                .map_err(|e| format!("{}: voice instructions: {e}", shown.display()))?;
            value = SettingValue::Text(flow.label(&path));
            flow.voice = Some(path);
            origin = shown.display().to_string();
        }
        flags.push(Given {
            target: Target::Name(spec),
            value,
            origin,
        });
    }
    Ok((flags, file.presets.rooted(folder), Arc::new(flow)))
}

#[cfg(test)]
mod tests;
