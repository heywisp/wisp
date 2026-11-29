use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use wisp_protocol::log::LogEvent;
use wisp_protocol::{AgentEvent, ContentBlock, Role, Secret, shown_ends};

use super::{Agent, Durability};
use crate::secrets::kept::{breaks_run, checked, find_spans};
use crate::session::{Redactions, json_strings, maskable};

pub(crate) enum Wanted {
    Seen {
        name: String,
        starts_with: String,
        ends_with: String,
    },
    Sent {
        name: String,
        value: Secret,
    },
}

pub(crate) enum Found {
    Nothing,
    One(Secret),
    Several,
}

pub(crate) enum Answer {
    Seen(Found),
    Sent(bool),
}

pub(crate) struct Find {
    pub(crate) question: Wanted,
    pub(crate) reply: oneshot::Sender<Answer>,
}

impl Agent {
    fn sent_values(&self, call_id: &str) -> Vec<Value> {
        let end = self
            .history
            .iter()
            .rposition(|message| {
                message.role == Role::Assistant
                    && message.content.iter().any(
                        |block| matches!(block, ContentBlock::ToolUse { id, .. } if id == call_id),
                    )
            })
            .unwrap_or(self.history.len());
        let from = self.view_from().min(end);
        self.session
            .system
            .iter()
            .map(|system| Value::String(system.clone()))
            .chain(
                self.head_blocks()
                    .into_iter()
                    .filter_map(|block| serde_json::to_value(block).ok()),
            )
            .chain(
                self.history[from..end]
                    .iter()
                    .filter_map(|message| serde_json::to_value(message).ok()),
            )
            .collect()
    }

    pub(super) async fn answer_find(
        &mut self,
        call_id: &str,
        find: Find,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let Find { question, reply } = find;
        let sent = self.sent_values(call_id);
        let mut texts = Vec::new();
        for value in &sent {
            json_strings(value, &mut texts);
        }
        let answer = match question {
            Wanted::Seen {
                name,
                starts_with,
                ends_with,
            } => {
                let spans: Vec<String> = find_spans(&texts, &starts_with, &ends_with, None)
                    .into_iter()
                    .filter(|span| checked(span.as_bytes()).is_ok())
                    .collect();
                match spans.as_slice() {
                    [] => Answer::Seen(Found::Nothing),
                    [value] => {
                        self.mark_seen(&name, value, events).await;
                        Answer::Seen(Found::One(Secret::new(value)))
                    }
                    _ => Answer::Seen(Found::Several),
                }
            }
            Wanted::Sent { name, value } => {
                let seen = Redactions::held_only([value.expose().to_owned()]);
                let was_sent = texts.iter().any(|text| seen.has_secret_check_match(text));
                if was_sent {
                    self.mark_seen(&name, value.expose(), events).await;
                }
                Answer::Sent(was_sent)
            }
        };
        let _ = reply.send(answer);
    }

    async fn mark_seen(&mut self, name: &str, value: &str, events: &mpsc::Sender<AgentEvent>) {
        let Some((starts_with, ends_with)) = shown_ends(value) else {
            return;
        };
        if !maskable(value) || value.contains(breaks_run) {
            return;
        }
        let record = LogEvent::SecretSeen {
            name: name.to_owned(),
            length: u64::try_from(value.chars().count()).unwrap_or(u64::MAX),
            starts_with: starts_with.to_owned(),
            ends_with: ends_with.to_owned(),
        };
        self.log_unboxed(events, record, Durability::Sync).await;
    }
}
