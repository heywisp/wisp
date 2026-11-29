use std::any::Any;

use serde_json::{Map, Value, json};
use wisp_plugin_api::host::{CallContext, Host, JobEnd};
use wisp_plugin_api::kept_secrets::{
    KeepCommand, KeepEnd, KeepRefusal, KeepSource, Kept, Ran, SeenEnds,
};
use wisp_plugin_api::tools::{
    ClientTool, Effect, Prepared, Purpose, Tags, Timeouts, ToolDef, ToolKind, ToolMeta,
};
use wisp_plugin_api::types::{
    Action, Completed, Display, Fact, Outcome, OutputKind, ToolRun, Verbs,
};
use wisp_tool_text::jobs::{BASH_ARGS, ended_sentence_named};
use wisp_tool_text::question::SECRET_TOOL;

pub const NAME: &str = "keep_secret";
pub const LIMIT_MS: u64 = 120_000;

pub const ENDS_MIN: usize = 4;
pub const ENDS_MAX: usize = 16;

const FIELDS: [&str; 4] = ["name", "command", "starts_with", "ends_with"];

pub const NAME_RULE: &str =
    "a variable name (letters, digits and _) that contains KEY, TOKEN, SECRET or PASSWORD";

fn description() -> String {
    format!(
        "Keep a secret that a program on this computer can print (a password manager's, vault's, keychain's or cloud tool's command line) under a name, so that commands can use it while you never see it. Use this, never bash or {SECRET_TOOL}, for such a secret; {SECRET_TOOL} is for a secret only the user knows. Give a name and a command that prints only the secret, on one line. Wisp runs the command itself, without a terminal, and keeps what it prints in memory: it never reaches you, the screen or the session log. The name is {NAME_RULE}, such as DEPLOY_TOKEN. Then write $NAME or ${{NAME:?}} in each command that needs the secret, for example curl -H \"Authorization: Bearer $DEPLOY_TOKEN\" https://example.invalid/deploy. Only a command that writes the name gets the secret, and every program that command starts gets it too, so name it in a command of its own, not in one that also installs or builds. ${{NAME:?}} stops a command when the name isn't kept, and a script that reads the variable on its own gets it as NAME=\"$NAME\" ./script. Never print it: Wisp hides it in what a command prints, but only when it is long enough, and the result says when it is not. Processes kept running after Wisp quits don't get it. Keeping a name again replaces its value. If a secret has already appeared in this chat, because you or a tool printed it, give `starts_with` and `ends_with` instead of `command`: its first and last few characters ({ENDS_MIN} to {ENDS_MAX} each, copied from where it appeared, never the whole value). Wisp finds the whole value in what was already sent, keeps it under the name and hides it from then on, but cannot unsend it: pick a name that no program reads on its own, unless the user wants the value used, and tell the user to replace the secret where it was issued. If the lookup fails, the result holds the program's error message with the secret blanked out; the lookup has no terminal, so a vault that wants a password typed stays locked for it: say so to the user."
    )
}

pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": format!("The name to keep the secret under: {NAME_RULE}, such as DEPLOY_TOKEN.")
            },
            "command": {
                "type": "string",
                "description": "A shell command that prints the secret and nothing else, on one line, such as my-vault get deploy-token. Give this, or starts_with and ends_with."
            },
            "starts_with": {
                "type": "string",
                "minLength": ENDS_MIN,
                "maxLength": ENDS_MAX,
                "description": "For a secret that already appeared: its first few characters, with no spaces."
            },
            "ends_with": {
                "type": "string",
                "minLength": ENDS_MIN,
                "maxLength": ENDS_MAX,
                "description": "For a secret that already appeared: its last few characters, with no spaces."
            }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

pub enum Source {
    Command(String),
    Seen {
        starts_with: String,
        ends_with: String,
    },
}

pub struct Keeping {
    pub name: String,
    pub source: Source,
}

fn text(map: &Map<String, Value>, field: &str) -> Result<String, String> {
    map.get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("`{field}` must be text, not empty"))
}

fn fragment(map: &Map<String, Value>, field: &str) -> Result<String, String> {
    map.get(field)
        .and_then(Value::as_str)
        .filter(|text| {
            (ENDS_MIN..=ENDS_MAX).contains(&text.chars().count())
                && !text.chars().any(char::is_whitespace)
        })
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("`{field}` must be {ENDS_MIN} to {ENDS_MAX} characters with no spaces")
        })
}

pub fn parse(input: &Value) -> Result<Keeping, String> {
    let map = input.as_object().ok_or("input must be an object")?;
    if let Some(key) = map.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(format!("unknown field `{key}`"));
    }
    let name = text(map, "name")?;
    let seen = map.contains_key("starts_with") || map.contains_key("ends_with");
    let source = match (map.contains_key("command"), seen) {
        (true, false) => Source::Command(text(map, "command")?),
        (false, true) => Source::Seen {
            starts_with: fragment(map, "starts_with")?,
            ends_with: fragment(map, "ends_with")?,
        },
        _ => return Err("give `command`, or `starts_with` and `ends_with`".to_owned()),
    };
    Ok(Keeping { name, source })
}

pub fn parse_text(input: &str) -> Result<Keeping, String> {
    let value: Value =
        serde_json::from_str(input).map_err(|e| format!("input is not JSON: {e}"))?;
    parse(&value)
}

pub fn display(name: &str, command: Option<&str>) -> Display {
    let target = match command {
        Some(command) => format!(
            "{name}  {}",
            command
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default()
        ),
        None => name.to_owned(),
    };
    Display {
        action: Action::Other(NAME.to_owned()),
        verbs: Some(Verbs {
            doing: "Keeping secret".to_owned(),
            done: "Kept secret".to_owned(),
            failed: "couldn't keep".to_owned(),
        }),
        target,
        output: OutputKind::None,
        view: None,
        title: None,
    }
}

pub fn rejected(input: &str) -> Display {
    let value: Value = serde_json::from_str(input).unwrap_or_default();
    let field = |field: &str| value.get(field).and_then(Value::as_str);
    display(
        field("name").unwrap_or_default(),
        field("command").filter(|command| !command.trim().is_empty()),
    )
}

fn sentence(end: &KeepEnd, name: &str) -> String {
    match end {
        KeepEnd::Kept(Kept {
            hidden,
            already_sent,
        }) => {
            let mut said = format!(
                "Kept {name}; write ${name} in the commands that need it and never print it."
            );
            if !hidden {
                said.push_str(" It is too short for Wisp to hide in what a command prints, so anything that prints it shows it.");
            }
            if *already_sent {
                said.push_str(" It was already sent to the AI in this chat: tell the user to replace it where it was issued; if another agent started you, tell it in your report.");
            }
            said
        }
        KeepEnd::Refused(KeepRefusal::BadName) => format!(
            "Not kept: that isn't a name a secret can have. Use {NAME_RULE}, such as DEPLOY_TOKEN."
        ),
        KeepEnd::Refused(KeepRefusal::NotText) => "Not kept: the command printed something that isn't text. Make it print only the secret.".to_owned(),
        KeepEnd::Refused(KeepRefusal::Empty) => "Not kept: the command printed nothing.".to_owned(),
        KeepEnd::Refused(KeepRefusal::TooLong) => "Not kept: the command printed more than any secret holds. Make it print only the secret.".to_owned(),
        KeepEnd::Refused(KeepRefusal::ManyLines) => "Not kept: the command printed more than one line. Make it print only the secret, on one line.".to_owned(),
        KeepEnd::Refused(KeepRefusal::Control) => "Not kept: the command printed a control character, so it isn't a plain secret.".to_owned(),
        KeepEnd::Refused(KeepRefusal::NotSeen) => "Not kept: nothing sent in this chat starts and ends with those characters. The secret may already be hidden, or older than the chat's last summary; if a program on this computer can print it, keep it with that command instead.".to_owned(),
        KeepEnd::Refused(KeepRefusal::SeveralSeen) => "Not kept: more than one value sent in this chat starts and ends with those characters. Give longer starts_with and ends_with.".to_owned(),
        KeepEnd::Exited(Ran { exit, errors }) => {
            let ended = ended_sentence_named("the command", &JobEnd::Exited(*exit));
            if errors.trim().is_empty() {
                format!("Not kept: {ended} It printed no error message.")
            } else {
                format!("Not kept: {ended} Its error message, with any secret blanked out:\n{errors}")
            }
        }
        KeepEnd::Failed(message) => format!("Not kept: the command couldn't be run: {message}"),
        KeepEnd::Stopped => "Not kept: the lookup was stopped before it finished.".to_owned(),
        KeepEnd::Unavailable => "Not kept: no secret can be kept in this session.".to_owned(),
    }
}

pub fn finish(name: &str, end: &KeepEnd) -> ToolRun {
    let mut run = match end {
        KeepEnd::Kept(_) => ToolRun::completed(),
        KeepEnd::Stopped => ToolRun::new(Outcome::Cancelled),
        _ => ToolRun::new(Outcome::Completed(Completed {
            is_error: true,
            exit: None,
        })),
    };
    if matches!(
        end,
        KeepEnd::Kept(Kept {
            already_sent: true,
            ..
        })
    ) {
        run.facts.push(Fact::AlreadySent(name.to_owned()));
    }
    run.with_result(sentence(end, name))
}

pub async fn run(host: &dyn Host, call: Keeping, ctx: &dyn CallContext) -> ToolRun {
    let source = match call.source {
        Source::Command(command) => {
            let Some(bash) = host.which("bash") else {
                return finish(
                    &call.name,
                    &KeepEnd::Failed("bash wasn't found on this computer".to_owned()),
                );
            };
            KeepSource::Command(KeepCommand {
                program: bash,
                args: BASH_ARGS
                    .into_iter()
                    .map(str::to_owned)
                    .chain([command])
                    .collect(),
            })
        }
        Source::Seen {
            starts_with,
            ends_with,
        } => KeepSource::Seen(SeenEnds {
            starts_with,
            ends_with,
        }),
    };
    let end = host
        .kept_secrets()
        .keep(call.name.clone(), source, ctx)
        .await;
    finish(&call.name, &end)
}

pub fn meta() -> ToolMeta {
    ToolMeta {
        effect: Effect::NonIdempotent,
        tags: Tags::default(),
        parallel_safe: false,
        timeouts: Timeouts {
            default_ms: LIMIT_MS,
            max_ms: Some(LIMIT_MS),
        },
        saves_output: false,
        needs_workspace: true,
        ends_reply: false,
        asks_user: false,
        reports_jobs: false,
        writing: Some("a kept secret".to_owned()),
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

impl Prepared for Keeping {
    fn display(&self) -> Display {
        display(
            &self.name,
            match &self.source {
                Source::Command(command) => Some(command),
                Source::Seen { .. } => None,
            },
        )
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any + Send> {
        self
    }
}
