use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wisp_core::agents::Presets;
use wisp_core::endpoints::ConfigFile;
use wisp_core::flow::git::{TABLE, run};
use wisp_core::flow::{only_roles, project_flow};
use wisp_core::instructions::flow::{FlowFiles, FlowPlace, SETTINGS_FILE};
use wisp_core::secrets::work_tree;
use wisp_core::settings::{Given, START_ORIGIN};
use wisp_core::workspace::private_folder;
use wisp_protocol::InstructionsSource;
use wisp_protocol::settings::{Kind, Place, SettingValue, Target, names};

pub type Project = (Option<Given>, Presets, Arc<FlowPlace>);

pub struct Off {
    pub label: String,
    pub reason: String,
}

pub fn package(
    folder: &Path,
    label: &Path,
) -> Result<(Vec<Given>, Presets, Arc<FlowPlace>), String> {
    if !FlowPlace::is_label(label) {
        return Err("the flow label must be relative".to_owned());
    }
    let flow = FlowPlace {
        folder: folder.to_owned(),
        label: label.to_owned(),
        tracked: None,
        private: None,
        voice: None,
    };
    load(flow, false)
}

pub fn project(root: &Path, source: &InstructionsSource) -> Result<Option<Project>, Off> {
    if *source != InstructionsSource::Auto {
        return Ok(None);
    }
    let Some((_, top)) = work_tree(root) else {
        return Ok(None);
    };
    let Ok(text) = run(Some(&top), &["show", &format!("HEAD:{TABLE}")], None) else {
        return Ok(None);
    };
    let off = |label: &str, reason: &str| Off {
        label: label.to_owned(),
        reason: reason.to_owned(),
    };
    let label = match project_flow(&text) {
        Ok(Some(label)) => label,
        Ok(None) => return Ok(None),
        Err(reason) => return Err(off(TABLE, &reason)),
    };
    let args = ["ls-tree", "-rz", "--name-only", "HEAD", "--", &label];
    let listed =
        run(Some(&top), &args, None).map_err(|_| off(&label, "its files can't be listed"))?;
    let prefix = format!("{label}/");
    let tracked: BTreeSet<PathBuf> = listed
        .split('\0')
        .filter_map(|name| name.strip_prefix(&prefix))
        .map(PathBuf::from)
        .collect();
    let place = FlowPlace {
        folder: top.join(&label),
        label: PathBuf::from(&label),
        tracked: Some(tracked),
        private: private_folder(&top),
        voice: None,
    };
    let (flags, presets, place) = load(place, true).map_err(|reason| off(&label, &reason))?;
    let start = flags.into_iter().next();
    if start
        .as_ref()
        .is_some_and(|given| !presets.holds(&given.value.text()))
    {
        return Err(off(&label, "its preset names no role"));
    }
    Ok(Some((start, presets, place)))
}

fn load(
    mut flow: FlowPlace,
    project: bool,
) -> Result<(Vec<Given>, Presets, Arc<FlowPlace>), String> {
    let folder = flow.folder.clone();
    let shown = flow.settings_label();
    let text = FlowFiles(&flow)
        .read_text(&folder.join(SETTINGS_FILE))
        .map_err(|e| format!("{}: {e}", shown.display()))?;
    if project {
        only_roles(&text)?;
    }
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
    Ok((flags, file.presets.rooted(&folder), Arc::new(flow)))
}

#[cfg(test)]
mod tests;
