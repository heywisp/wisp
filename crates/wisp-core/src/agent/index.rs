use std::collections::BTreeSet;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use wisp_protocol::{AgentEvent, Role};

use super::{Agent, tool_call};
use crate::tool::{InvalidInput, Prepared, SEARCH_CAPABILITY, ToolEntry};

impl Agent {
    pub(super) async fn refresh_index(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let Some(host) = self.hooks.host.clone() else {
            return;
        };
        let allowed = self.index_allowed();
        let off = self.turned_off(&self.settings.session);
        host.set_managing(crate::plugin::host::manage::Managing {
            shell: self.toolbox.provider_in("shell", &allowed).is_some(),
            child: self.is_child(),
            window: self.user_input,
            path: self.path().to_string(),
        });
        host.set_switching(self.switching(&allowed, &off));
        host.index_turned_off(off);
        self.gather_entries(events).await;
    }

    pub(super) fn index_allowed(&self) -> BTreeSet<String> {
        let allowed = self.permitted_tools().unwrap_or_else(|| {
            let mut allowed = self.toolbox.enabled().clone();
            if self.toolbox.provider_of(SEARCH_CAPABILITY).is_some()
                && let Some(registry) = &self.hooks.registry
            {
                allowed.extend(self.toolbox.held_names().into_iter().filter(|name| {
                    registry
                        .dynamic_owner_on(name, &self.hooks.switches.off)
                        .is_some()
                }));
            }
            if let Some(registry) = &self.hooks.registry {
                allowed.retain(|name| {
                    !registry.dynamic(name)
                        || registry
                            .dynamic_owner_on(name, &self.hooks.switches.off)
                            .is_some()
                });
            }
            allowed
        });
        let mut off = self.turned_off(&self.settings.session);
        if let Some(host) = &self.hooks.host {
            off.extend(host.mcp().disabled_entries().into_keys());
        }
        &allowed - &off
    }

    pub(super) async fn gather_entries(&mut self, events: &mpsc::Sender<AgentEvent>) {
        let Some(host) = self.hooks.host.clone() else {
            return;
        };
        let allowed = self.index_allowed();
        if !host.index_dirty() && host.index_tools_match(&self.toolbox, &allowed) {
            return;
        }
        let sources = self
            .hooks
            .registry
            .as_ref()
            .map(|registry| {
                registry.index_sources(&self.hooks.engine.plugins(), &self.hooks.switches.off)
            })
            .unwrap_or_default();
        let problems = host
            .gather_index_sources(&self.toolbox, &allowed, sources)
            .await;
        if !problems.is_empty() {
            self.log_reloaded(
                &super::reload::Reloaded {
                    notes: problems
                        .into_iter()
                        .map(|problem| wisp_protocol::plugin::PluginNote {
                            plugin: problem.plugin,
                            message: problem.message,
                        })
                        .collect(),
                    ..Default::default()
                },
                self.turns,
                events,
            )
            .await;
        }
    }

    pub(super) fn runnable_tool(&self, name: &str) -> Option<&ToolEntry> {
        self.toolbox
            .get(name)
            .or_else(|| self.toolbox.held_tool(name))
            .or_else(|| {
                self.toolbox
                    .runner(crate::search::WEB_SEARCH)
                    .filter(|runner| runner.spec().name == name)
            })
    }

    pub(super) fn hidden_mcp_name(&self, name: &str) -> bool {
        self.hooks
            .host
            .as_ref()
            .is_some_and(|host| host.mcp().entry_name_hidden(name))
    }

    pub(super) fn lookup_is_safe(&self, text: &str) -> bool {
        crate::plugin::host::lookup_is_safe(
            text,
            self.hooks.host.as_deref(),
            self.tools
                .as_ref()
                .and_then(|env| env.workspace.home.as_deref()),
        )
    }

    pub(super) fn names_tool(&self, name: &str) -> bool {
        self.runnable_tool(name)
            .is_none_or(|tool| crate::plugin::host::names_plugin(tool.tool().id()))
    }

    pub(super) fn names_call(&self, id: &str) -> bool {
        let Some(reply) = self
            .history
            .last()
            .filter(|reply| reply.role == Role::Assistant)
        else {
            return true;
        };
        let mut calls = reply
            .content
            .iter()
            .filter_map(tool_call)
            .filter(|(call, _, _)| *call == id);
        let (Some((_, name, input)), None) = (calls.next(), calls.next()) else {
            return true;
        };
        let caller = crate::plugin::caller::Caller::read_only_agent();
        match caller.sync_scope(|| self.forward_call(name, input.as_ref())) {
            Ok(Some((target, _))) => self.names_tool(&target),
            Ok(None) => self.tool_forwards(name) || self.names_tool(name),
            Err(_) => true,
        }
    }

    pub(super) fn forward_call(
        &self,
        name: &str,
        input: &Value,
    ) -> Result<Option<(String, Value)>, String> {
        let Some(registry) = &self.hooks.registry else {
            return Ok(None);
        };
        if !registry.forwards(name) || !self.toolbox.is_enabled(name) {
            return Ok(None);
        }
        let object = input
            .as_object()
            .ok_or_else(|| format!("{name} takes an object with name and optional input"))?;
        if object.keys().any(|key| key != "name" && key != "input") {
            return Err(format!("{name} takes only name and input"));
        }
        let target = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "name must be a string".to_owned())?;
        if !self.lookup_is_safe(target) {
            return Err(wisp_tool_text::index::INVALID_TARGET.to_owned());
        }
        let Some(host) = &self.hooks.host else {
            return Ok(None);
        };
        let mcp = host.mcp();
        if let Some(server) = mcp.disabled_entries().get(target) {
            return Err(wisp_tool_text::manage::turned_off(server));
        }
        if mcp.entry_name_hidden(target) {
            return Err(crate::mcp::HELD_CREDENTIAL.into());
        }
        if host.index_parameters(target).is_none() {
            if self.turned_off(&self.settings.session).contains(target) {
                return Err(wisp_tool_text::manage::turned_off(target));
            }
            let dynamic =
                self.runnable_tool(target).is_none() && self.dynamic_plugin(target).is_some();
            if (dynamic || registry.knows_tool(target))
                && host
                    .index_kind(target)
                    .is_some_and(|kind| kind != wisp_plugin_api::index::Kind::Tool)
            {
                return Ok(None);
            }
            if dynamic {
                return Ok(Some((
                    target.to_owned(),
                    object.get("input").cloned().unwrap_or_else(|| json!({})),
                )));
            }
            if registry.knows_tool(target) {
                return Err(format!("tool `{target}` is off; it cannot be run"));
            }
            return Ok(None);
        }
        if registry.forwards(target) {
            return Err("a forwarding tool cannot call another forwarding tool".to_owned());
        }
        Ok(Some((
            target.to_owned(),
            object.get("input").cloned().unwrap_or_else(|| json!({})),
        )))
    }

    pub(super) fn dynamic_plugin(
        &self,
        name: &str,
    ) -> Option<(String, std::sync::Arc<dyn wisp_plugin_api::Plugin>)> {
        if self.toolbox.provider_of(SEARCH_CAPABILITY).is_none() && !self.declared_tool(name) {
            return None;
        }
        let id = self
            .hooks
            .registry
            .as_ref()?
            .dynamic_owner_on(name, &self.hooks.switches.off)?;
        Some((id.into(), self.hooks.engine.plugin(id)?))
    }

    pub(super) fn prepare_missing_dynamic<'a>(
        &self,
        name: &'a str,
        input: &'a Value,
    ) -> wisp_plugin_api::BoxFuture<'a, Result<Prepared, InvalidInput>> {
        if self.hidden_mcp_name(name) {
            return Box::pin(std::future::ready(Err(InvalidInput::new(
                crate::mcp::HELD_CREDENTIAL,
            ))));
        }
        let owner = self.dynamic_plugin(name);
        Box::pin(async move {
            let missing = || InvalidInput::new(format!("there is no tool named `{name}`"));
            let Some((id, plugin)) = owner else {
                return Err(missing());
            };
            crate::plugin::caller::Caller::default()
                .scope(async {
                    let text = input.to_string();
                    let future = wisp_contain::contain(|| plugin.prepare(name, &text))
                        .map_err(|_| InvalidInput::new(crate::plugin::panicked(&id)))?;
                    match wisp_contain::Contained::new(future).await {
                        Ok(Err(error)) => Err(InvalidInput::new(error)),
                        Ok(Ok(_)) => Err(missing()),
                        Err(_) => Err(InvalidInput::new(crate::plugin::panicked(&id))),
                    }
                })
                .await
        })
    }

    pub(super) fn rejected_dynamic_owner(
        &self,
        name: &str,
    ) -> Option<std::sync::Arc<dyn wisp_plugin_api::Plugin>> {
        if self.hidden_mcp_name(name) {
            return None;
        }
        self.dynamic_plugin(name).map(|(_, plugin)| plugin)
    }

    pub(super) fn rejected_dynamic_with<'a>(
        owner: Option<std::sync::Arc<dyn wisp_plugin_api::Plugin>>,
        name: &'a str,
        input: &'a Value,
    ) -> wisp_plugin_api::BoxFuture<'a, Option<wisp_protocol::ToolDisplay>> {
        Box::pin(async move {
            let plugin = owner?;
            let text = input.to_string();
            let future = wisp_contain::contain(|| plugin.rejected_display(name, &text)).ok()?;
            let shown = wisp_contain::Contained::new(future).await.ok()??;
            crate::plugin::convert::display(shown).ok()
        })
    }

    pub(super) fn rejected_dynamic<'a>(
        &self,
        name: &'a str,
        input: &'a Value,
    ) -> wisp_plugin_api::BoxFuture<'a, Option<wisp_protocol::ToolDisplay>> {
        Self::rejected_dynamic_with(self.rejected_dynamic_owner(name), name, input)
    }

    pub(super) fn prepare_runnable<'a>(
        &'a self,
        name: &'a str,
        input: &'a Value,
    ) -> wisp_plugin_api::BoxFuture<'a, Result<Prepared, InvalidInput>> {
        if self.hidden_mcp_name(name) {
            return Box::pin(std::future::ready(Err(InvalidInput::new(
                crate::mcp::HELD_CREDENTIAL,
            ))));
        }
        let Some(tool) = self.runnable_tool(name).cloned() else {
            return self.prepare_missing_dynamic(name, input);
        };
        let dynamic = self
            .hooks
            .registry
            .as_ref()
            .is_some_and(|registry| registry.dynamic(name));
        Box::pin(async move {
            tool.prepare(input).await.map_err(|error| {
                if dynamic {
                    return error;
                }
                InvalidInput::new(wisp_tool_text::index::parameters(
                    &error.message,
                    &tool.spec().input_schema.to_string(),
                ))
            })
        })
    }
}
