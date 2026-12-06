use std::collections::VecDeque;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use tokio::sync::{mpsc, oneshot, watch};
use wisp_core::endpoints::host::{EndpointHost, SaveOutcome, admit_save};
use wisp_protocol::endpoint::SET_UP_FIRST;
use wisp_protocol::subscription_auth::AuthEvent;
use wisp_protocol::voice::{VoiceCommand, VoiceEvent};
use wisp_protocol::{AgentEvent, ClientCommand, ErrorKind, RejectKind};
use wisp_start::scrub::Scrub;
use wisp_tui::app::setup::SessionStart;

pub(crate) fn refusal(command: &ClientCommand) -> AgentEvent {
    if let ClientCommand::Voice {
        command: VoiceCommand::Start { call, .. },
    } = command
    {
        let event = VoiceEvent::failed(call.clone(), ErrorKind::InvalidRequest, SET_UP_FIRST);
        return AgentEvent::Voice { event };
    }
    AgentEvent::Rejected {
        reason: SET_UP_FIRST.to_owned(),
        id: command.input_id().cloned(),
        kind: Some(RejectKind::Endpoint),
        request: command.request(),
    }
}

type SignIns<'a> = FuturesUnordered<BoxFuture<'a, AuthEvent>>;

async fn signed(scrub: &Scrub, events: &mpsc::Sender<AgentEvent>, event: AuthEvent) {
    scrub
        .send(events, AgentEvent::SubscriptionAuth { event })
        .await;
}

async fn sign_ins_end(
    host: &dyn EndpointHost,
    signing: &mut SignIns<'_>,
    scrub: &Scrub,
    events: &mpsc::Sender<AgentEvent>,
) {
    host.cancel_auth();
    while let Some(event) = signing.next().await {
        signed(scrub, events, event).await;
    }
}

pub(crate) async fn serve<T>(
    host: &dyn EndpointHost,
    mut commands: mpsc::Receiver<ClientCommand>,
    events: mpsc::Sender<AgentEvent>,
    started: oneshot::Sender<Result<SessionStart, String>>,
    start: impl AsyncFnOnce(String, Vec<String>) -> Result<(SessionStart, T), String>,
) -> Option<T> {
    let scrub = Scrub::default();
    let (cancel, _) = watch::channel(false);
    let mut waiting: VecDeque<ClientCommand> = VecDeque::new();
    let mut signing = SignIns::new();
    loop {
        let command = match waiting.pop_front() {
            Some(command) => command,
            None => tokio::select! {
                next = commands.recv() => match next {
                    Some(command) => command,
                    None => {
                        sign_ins_end(host, &mut signing, &scrub, &events).await;
                        return None;
                    }
                },
                Some(event) = signing.next(), if !signing.is_empty() => {
                    signed(&scrub, &events, event).await;
                    continue;
                }
            },
        };
        match command {
            ClientCommand::SlotsShown { .. } | ClientCommand::Terminal { .. } => continue,
            ClientCommand::SubscriptionAuth { command } => {
                signing.push(host.auth(command));
                continue;
            }
            _ => {}
        }
        if let ClientCommand::StartOn {
            account, follow, ..
        } = command
        {
            sign_ins_end(host, &mut signing, &scrub, &events).await;
            if commands.is_closed() {
                return None;
            }
            return match start(account, follow).await {
                Ok((session, task)) => {
                    drop(started.send(Ok(session)));
                    Some(task)
                }
                Err(e) => {
                    drop(started.send(Err(e)));
                    None
                }
            };
        }
        let ClientCommand::SaveEndpoint {
            request,
            endpoint,
            key,
            check,
        } = command
        else {
            scrub.send(&events, refusal(&command)).await;
            if events.is_closed() {
                return None;
            }
            continue;
        };
        if let Err(reason) = admit_save(&endpoint, &key) {
            scrub
                .send(&events, AgentEvent::endpoint_refused(Some(request), reason))
                .await;
            if events.is_closed() {
                return None;
            }
            continue;
        }
        let mut save = host.save(endpoint, key, check, cancel.subscribe());
        let mut open = true;
        let outcome = loop {
            tokio::select! {
                outcome = &mut save => break outcome,
                Some(event) = signing.next(), if !signing.is_empty() => signed(&scrub, &events, event).await,
                next = commands.recv(), if open => match next {
                    Some(ClientCommand::SlotsShown { .. } | ClientCommand::Terminal { .. }) => {}
                    Some(ClientCommand::SubscriptionAuth { command }) => {
                        signing.push(host.auth(command));
                    }
                    Some(other) => waiting.push_back(other),
                    None => {
                        open = false;
                        cancel.send_replace(true);
                        host.cancel_auth();
                    }
                },
            }
        };
        let answer = match outcome {
            Ok(SaveOutcome::Saved(saved)) => Some(AgentEvent::EndpointSaved {
                answers: request,
                name: saved.name,
                store: saved.store,
                check: saved.check,
                notes: saved.notes,
            }),
            Ok(SaveOutcome::NotSaved(not)) => Some(AgentEvent::EndpointNotSaved {
                answers: request,
                name: not.name,
                why: not.why,
            }),
            Ok(SaveOutcome::Cancelled) => None,
            Err(e) => Some(AgentEvent::endpoint_refused(Some(request), e.to_string())),
        };
        if let Some(answer) = answer {
            scrub.send(&events, answer).await;
        }
        if !open {
            for other in waiting.drain(..) {
                scrub.send(&events, refusal(&other)).await;
            }
            sign_ins_end(host, &mut signing, &scrub, &events).await;
            return None;
        }
    }
}

#[cfg(test)]
mod tests;
