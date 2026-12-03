pub mod keep;

use std::any::Any;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use wisp_plugin_api::host::{CallContext, Host, SecretAsk};
use wisp_plugin_api::prompt::{At, Prior, Rendered};
use wisp_plugin_api::questions::{Prompt, SecretPosted, Withdrawn};
use wisp_plugin_api::tools::{
    BoxEnd, BuildContext, ClientTool, Effect, Prepared, Purpose, Tags, Timeouts, ToolDef, ToolKind,
    ToolMeta,
};
use wisp_plugin_api::types::{Action, Display, Failure, Outcome, OutputKind, ToolRun, Verbs};
use wisp_plugin_api::{BoxFuture, Bundled, Plugin};
use wisp_tool_text::jobs;
use wisp_tool_text::prompts::{
    limit_words, withdraw_check, withdraw_description, withdraw_display,
};
use wisp_tool_text::question::{SECRET_TOOL, WITHDRAW_FIELD};

pub const MANIFEST: &str = include_str!("../wisp-plugin.toml");

pub fn bundled() -> Bundled {
    Bundled {
        manifest: MANIFEST,
        instantiate,
    }
}

fn instantiate(host: Arc<dyn Host>) -> Arc<dyn Plugin> {
    Arc::new(AskSecret { host })
}

pub const NAME: &str = SECRET_TOOL;
pub const PROCESS_MIN: u32 = 1;
pub const SHOW_MIN: u8 = 0;
pub const SHOW_MAX: u8 = 16;
pub const NAME_CHARS: usize = 40;
pub const REASON_CHARS: usize = 200;
const SHOW_TAIL: u8 = 4;
const PREFIX_EXAMPLE: &str = "tk-live-";

const FIELDS: [&str; 7] = [
    "process",
    "name",
    "reason",
    "end_input",
    "show_start",
    "show_end",
    WITHDRAW_FIELD,
];

pub fn description() -> String {
    let limit = limit_words();
    format!(
        "Ask the user for a secret (a password, an API key, a token) and have Wisp type it straight into a running process. A box opens where the user types or pastes it; you never see it and it never enters this conversation or the session log, so use this instead of asking in the chat. Give the number of the process that will read it. For a program that asks at a prompt (sudo, ssh, a login), run it with bash and tty, and call this once it waits at its prompt with echo off: the secret is typed and Enter pressed. For a command that reads the secret from standard input, such as wisp account add NAME --key-stdin or a password manager's command line, start it with bash and run_in_background, without tty, then call this with end_input true. For a command that wants the secret in an environment variable or inside other text, start a short script the same way that reads one line and passes it on (IFS= read -r S; TOKEN=\"$S\" exec the-command), and call this without end_input, since the script reads a whole line; never use one that puts the secret on a command line or prints it. If the result says the terminal would show what is typed, start the command again without tty so that it reads standard input; don't ask the user to take the terminal over for a secret. The call returns at once while the box stays on the user's screen; once they enter the secret, Wisp types it and a later message says whether it was typed, never what it was. A box nobody answers closes after {limit}, and only one such box or take-over request is open at a time; withdraw yours with {WITHDRAW_FIELD} set to true. Make this the last call of your reply: calls after it in the same reply are not run."
    )
}

pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "process": {
                "type": "integer",
                "minimum": PROCESS_MIN,
                "description": "The number of the running process that reads the secret."
            },
            "name": {
                "type": "string",
                "description": format!("What you are asking for, in a few words, shown as the box's title, such as \"sudo password\" or \"deploy token\". At most {NAME_CHARS} characters.")
            },
            "reason": {
                "type": "string",
                "description": format!("One sentence shown to the user: why it is needed and what will be done with it. At most {REASON_CHARS} characters.")
            },
            "end_input": {
                "type": "boolean",
                "description": "Close the process's input after the secret, with no line break, for a command that reads standard input to its end. Defaults to false: the secret is followed by Enter."
            },
            "show_start": {
                "type": "integer",
                "minimum": SHOW_MIN,
                "maximum": SHOW_MAX,
                "description": format!("How many characters at the start of a pasted secret the box shows, so the user can check it is the right one. Leave this and show_end out for a password or passphrase: the box then shows only stars. For a key or token with a public prefix, give the prefix's length here ({} for {PREFIX_EXAMPLE}) and {SHOW_TAIL} in show_end. For one with no public prefix, give {SHOW_MIN} here and {SHOW_TAIL} in show_end. Wisp shows less when the secret is short, and only stars for one typed by hand. Defaults to {SHOW_MIN}.", PREFIX_EXAMPLE.len())
            },
            "show_end": {
                "type": "integer",
                "minimum": SHOW_MIN,
                "maximum": SHOW_MAX,
                "description": format!("How many characters at the end of a pasted secret the box shows. Defaults to {SHOW_MIN}.")
            },
            WITHDRAW_FIELD: {
                "type": "boolean",
                "description": withdraw_description("your open secret box", &[])
            }
        },
        "additionalProperties": false
    })
}

fn line(map: &Map<String, Value>, field: &str, most: usize) -> Result<String, String> {
    map.get(field)
        .and_then(Value::as_str)
        .filter(|text| {
            !text.trim().is_empty()
                && text.chars().count() <= most
                && !text.chars().any(char::is_control)
        })
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("`{field}` must be one line of text, not empty, at most {most} characters")
        })
}

fn shown(map: &Map<String, Value>, field: &str) -> Result<u8, String> {
    match map.get(field) {
        None => Ok(SHOW_MIN),
        Some(value) => value
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| (SHOW_MIN..=SHOW_MAX).contains(n))
            .ok_or_else(|| {
                format!("`{field}` must be a whole number from {SHOW_MIN} to {SHOW_MAX}")
            }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Ask(SecretAsk),
    Withdraw,
}

pub fn parse(input: &Value) -> Result<Call, String> {
    let map = input.as_object().ok_or("input must be an object")?;
    if let Some(key) = map.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(format!("unknown field `{key}`"));
    }
    let alone = map.keys().all(|key| key == WITHDRAW_FIELD);
    if withdraw_check(map.get(WITHDRAW_FIELD).map(Value::as_bool), alone, &[])? {
        return Ok(Call::Withdraw);
    }
    let process = map
        .get("process")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= PROCESS_MIN)
        .ok_or_else(|| format!("`process` must be a whole number, {PROCESS_MIN} or more"))?;
    let end_input = match map.get("end_input") {
        None => false,
        Some(value) => value.as_bool().ok_or("`end_input` must be true or false")?,
    };
    Ok(Call::Ask(SecretAsk {
        process,
        name: line(map, "name", NAME_CHARS)?,
        reason: line(map, "reason", REASON_CHARS)?,
        end_input,
        show_start: shown(map, "show_start")?,
        show_end: shown(map, "show_end")?,
    }))
}

pub fn parse_text(input: &str) -> Result<Call, String> {
    let value: Value =
        serde_json::from_str(input).map_err(|e| format!("input is not JSON: {e}"))?;
    parse(&value)
}

pub fn display(call: &Call) -> Display {
    let ask = match call {
        Call::Ask(ask) => ask,
        Call::Withdraw => return withdraw_display(NAME, "the box"),
    };
    Display {
        action: Action::Other(NAME.to_owned()),
        verbs: Some(Verbs {
            doing: "Asking for".to_owned(),
            done: "Asked for".to_owned(),
            failed: "couldn't ask".to_owned(),
        }),
        target: ask.name.clone(),
        output: OutputKind::None,
        view: None,
        title: None,
    }
}

fn failed(sentence: String) -> ToolRun {
    ToolRun::new(Outcome::Failed(Failure {
        message: sentence.clone(),
        before_start: false,
    }))
    .with_result(sentence)
}

pub fn asked(ask: &SecretAsk, posted: SecretPosted) -> ToolRun {
    match posted {
        SecretPosted::Open => ToolRun::completed().with_result(jobs::secret_asked(
            &ask.name,
            ask.process,
            ask.end_input,
        )),
        SecretPosted::Busy(open) => failed(jobs::box_busy(open.as_ref())),
        SecretPosted::Unavailable => failed(jobs::secret_unavailable()),
        SecretPosted::Refused(refusal) => failed(jobs::secret_refused(refusal, ask.process)),
    }
}

pub fn withdrawn(withdrawn: Withdrawn) -> ToolRun {
    if withdrawn == Withdrawn::Done {
        return ToolRun::completed().with_result(jobs::SECRET_WITHDRAWN);
    }
    ToolRun::new(Outcome::Failed(Failure {
        message: jobs::SECRET_NOTHING_OPEN_MESSAGE.to_owned(),
        before_start: false,
    }))
    .with_result(jobs::SECRET_NOTHING_OPEN)
}

pub fn meta() -> ToolMeta {
    ToolMeta {
        effect: Effect::NonIdempotent,
        tags: Tags::default(),
        parallel_safe: false,
        timeouts: Timeouts {
            default_ms: 0,
            max_ms: None,
        },
        saves_output: false,
        needs_workspace: false,
        ends_reply: true,
        asks_user: true,
        reports_jobs: false,
        writing: Some("a secret request".to_owned()),
        purpose: Purpose::Run,
    }
}

pub fn def() -> ToolDef {
    ToolDef {
        name: NAME.to_owned(),
        kind: ToolKind::Client(ClientTool {
            description: description(),
            input_schema: schema().to_string(),
            meta: meta(),
        }),
        system_line: None,
        context_line: None,
    }
}

pub struct AskSecret {
    host: Arc<dyn Host>,
}

impl AskSecret {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self { host }
    }
}

struct Asking(Call);

impl Prepared for Asking {
    fn display(&self) -> Display {
        display(&self.0)
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any + Send> {
        Box::new(self.0)
    }
}

const SECTION: &str = "kept";

const KEPT_LIST: &str = "Kept secrets, set in each command that writes $NAME:";

fn render_kept(mut names: Vec<String>, previous: &Prior) -> Rendered {
    names.sort_unstable();
    let seen: Vec<&str> = previous.seen().map_or_else(Vec::new, |seen| {
        seen.split(',').filter(|name| !name.is_empty()).collect()
    });
    let gone: Vec<&str> = seen
        .iter()
        .copied()
        .filter(|name| !names.iter().any(|kept| kept.as_str() == *name))
        .collect();
    let added = names.iter().any(|name| !seen.contains(&name.as_str()));
    let list = format!("{KEPT_LIST} {}.", names.join(", "));
    let text = if !gone.is_empty() {
        let lost = format!(
            "Kept secrets gone since Wisp restarted: {}. Keep them again with {}, or ask the agent that kept them, before a command needs them.",
            gone.join(", "),
            keep::NAME
        );
        Some(if names.is_empty() {
            lost
        } else {
            format!("{lost} {list}")
        })
    } else {
        added.then_some(list)
    };
    Rendered {
        snapshot: names.join(","),
        text,
    }
}

impl Plugin for AskSecret {
    fn render_section<'a>(
        &'a self,
        name: &'a str,
        _at: At,
        previous: Prior,
        _target: Option<&'a str>,
    ) -> BoxFuture<'a, Rendered> {
        let rendered = match name {
            SECTION => render_kept(self.host.kept_secrets().names(), &previous),
            _ => Rendered::default(),
        };
        Box::pin(std::future::ready(rendered))
    }

    fn describe<'a>(&'a self, _ctx: &'a BuildContext) -> BoxFuture<'a, Vec<ToolDef>> {
        Box::pin(async { vec![def(), keep::def()] })
    }

    fn prepare<'a>(
        &'a self,
        tool: &'a str,
        input: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn Prepared>, String>> {
        Box::pin(async move {
            let call: Box<dyn Prepared> = match tool {
                keep::NAME => Box::new(keep::parse_text(input)?),
                _ => Box::new(Asking(parse_text(input)?)),
            };
            Ok(call)
        })
    }

    fn rejected_display<'a>(
        &'a self,
        tool: &'a str,
        input: &'a str,
    ) -> BoxFuture<'a, Option<Display>> {
        Box::pin(std::future::ready(
            (tool == keep::NAME).then(|| keep::rejected(input)),
        ))
    }

    fn time_limit_ms<'a>(&'a self, tool: &'a str, _input: &'a str) -> BoxFuture<'a, Option<u64>> {
        Box::pin(std::future::ready(
            (tool == keep::NAME).then_some(keep::LIMIT_MS),
        ))
    }

    fn box_letter<'a>(
        &'a self,
        tool: &'a str,
        input: &'a str,
        end: BoxEnd,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if tool != NAME {
                return None;
            }
            let Call::Ask(ask) = parse_text(input).ok()? else {
                return None;
            };
            let id = ask.process;
            Some(match end {
                BoxEnd::Entered => jobs::secret_entered(&ask.name, id, ask.end_input),
                BoxEnd::NotTyped(refusal) => jobs::secret_not_typed(id, refusal),
                BoxEnd::ProcessEnded(_) => jobs::secret_process_ended(id),
                BoxEnd::Stopped => jobs::secret_closed(&ask.name),
                BoxEnd::Expired => jobs::secret_expired(id),
                BoxEnd::WindowGone => jobs::secret_window_gone(id),
                BoxEnd::Typed | BoxEnd::AttachedOnly | BoxEnd::Declined => return None,
            })
        })
    }

    fn run<'a>(
        &'a self,
        call: Box<dyn Prepared>,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, ToolRun> {
        Box::pin(async move {
            let call = match call.into_any().downcast::<Call>() {
                Ok(call) => {
                    return match *call {
                        Call::Ask(ask) => {
                            let posted = self.host.questions().post_secret(ask.clone(), ctx).await;
                            asked(&ask, posted)
                        }
                        Call::Withdraw => {
                            let open = self
                                .host
                                .questions()
                                .withdraw(Prompt::Secret, None, ctx)
                                .await;
                            withdrawn(open)
                        }
                    };
                }
                Err(call) => call,
            };
            match call.downcast::<keep::Keeping>() {
                Ok(keeping) => keep::run(self.host.as_ref(), *keeping, ctx).await,
                Err(_) => ToolRun::failed_to_start(wisp_tool_text::output::WRONG_INPUT),
            }
        })
    }
}

#[cfg(test)]
mod tests;
