use super::{Input, Instant, Layer, MouseKind, PasteTarget, Presenter};
use crate::app::question::SETTLE;
use std::time::Duration;
use wisp_protocol::{AgentEvent, AgentPath, InputId};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InputFocus {
    pub(super) target: PasteTarget,
    owner: Option<AgentPath>,
    editing: Option<InputId>,
    call: Option<(String, bool)>,
}

#[derive(Default)]
pub(super) struct Interruption {
    pub(super) active: bool,
    ready: Option<InputFocus>,
    before: Option<Instant>,
}

impl Presenter {
    pub(super) fn focus(&mut self, at: Duration) -> InputFocus {
        let target = if self.auth_open() {
            PasteTarget::Layer(Layer::Auth)
        } else {
            self.paste_target(at)
        };
        let owner = self.chat.as_ref().map(|chat| chat.path.clone());
        let call = match target {
            PasteTarget::Layer(Layer::Question) => self
                .card
                .as_ref()
                .map(|card| (card.call_id().to_owned(), false)),
            PasteTarget::Layer(Layer::StepIn) => self.processes.request().map(|request| {
                (
                    request.call_id.clone(),
                    matches!(request.kind, crate::app::processes::StepKind::Secret { .. }),
                )
            }),
            _ => None,
        };
        InputFocus {
            target,
            owner,
            editing: self.inputs.editing().map(|edit| edit.id.clone()),
            call,
        }
    }

    pub(super) fn section_interrupted(&mut self, event: &AgentEvent, at: Duration) {
        if !matches!(
            event,
            AgentEvent::QuestionAsked { .. }
                | AgentEvent::AttachRequested { .. }
                | AgentEvent::SecretRequested { .. }
        ) {
            return;
        }
        if self.open_page().is_some() {
            self.close_section_page();
            self.interruption.active = true;
        }
        if self.interruption.active {
            self.interruption.ready = None;
            if let Some(reading) = &mut self.reading {
                reading.focus = None;
            }
            self.hold_hidden(at);
            self.painter.invalidate();
            self.frames.mark();
        }
    }

    pub(super) fn section_undrawn(&mut self) {
        if self.interruption.active {
            self.interruption.ready = None;
            if let Some(reading) = &mut self.reading {
                reading.focus = None;
            }
        }
    }

    fn has_interrupted_prompt(&self) -> bool {
        self.card.is_some() || self.step_in_shown()
    }

    pub(super) fn section_focus_painted(&mut self, drawn: Duration, sent: Instant) {
        if !self.interruption.active || self.resize_at.is_some() || self.pacing.unfocused() {
            return;
        }
        let focus = self.focus(drawn);
        let prompt = self.has_interrupted_prompt();
        let visible = match focus.target {
            PasteTarget::Layer(Layer::Question) => {
                self.card_holds(drawn) && self.drew(Layer::Question)
            }
            PasteTarget::Layer(Layer::StepIn) => {
                self.step_in_holds(drawn) && self.drew(Layer::StepIn)
            }
            PasteTarget::Composer | PasteTarget::Layer(Layer::Suggestions) if prompt => {
                !self.step_in_shown() && !self.composer.is_blank()
            }
            PasteTarget::Pager
            | PasteTarget::Attached
            | PasteTarget::Settings
            | PasteTarget::Chat => true,
            PasteTarget::Layer(layer) => self.drew(layer),
            _ => !prompt,
        };
        if visible {
            if !prompt || self.interruption.ready.as_ref() != Some(&focus) {
                self.interruption.before = Some(sent);
                self.interruption.ready = Some(focus);
                self.interruption.active = prompt;
            }
        } else {
            self.interruption.ready = None;
        }
    }

    pub(super) fn drops_interrupted_input(
        &mut self,
        input: &Input,
        observed: Instant,
        at: Duration,
    ) -> bool {
        let typing = matches!(input, Input::Key(_) | Input::Paste(_));
        let actionable =
            typing || matches!(input, Input::Mouse(mouse) if mouse.kind != MouseKind::Move);
        if !actionable || self.select.handed_off() {
            return false;
        }
        let stale = self
            .interruption
            .before
            .is_some_and(|before| observed < before);
        let waiting = self.interruption.active && {
            let focus = self.focus(at);
            self.interruption.ready.as_ref() != Some(&focus)
        };
        let received = self.at(observed);
        if self.interruption.active
            && (waiting || stale)
            && typing
            && at < received.saturating_add(SETTLE)
            && self.has_interrupted_prompt()
        {
            self.hold_hidden(received);
            if self.interruption.ready.take().is_some() {
                self.painter.invalidate();
            }
            self.frames.mark();
        }
        stale || waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::presenter::Reading;

    #[test]
    fn an_in_flight_read_cannot_regain_its_original_prompt_after_losing_focus() {
        let secret = |id: &str| InputFocus {
            target: PasteTarget::Layer(Layer::StepIn),
            call: Some((id.into(), true)),
            editing: None,
            owner: None,
        };
        let start = secret("prompt-a");
        let mut reading = Reading {
            focus: Some(start.clone()),
            since: Duration::ZERO,
            clipboard: true,
            shown: false,
            quiet: true,
        };
        reading.keep_focus(&start);
        assert_eq!(reading.focus.as_ref(), Some(&start));
        reading.keep_focus(&secret("prompt-b"));
        assert!(reading.focus.is_none());
        reading.keep_focus(&start);
        assert!(reading.focus.is_none());
        reading.keep_focus(&InputFocus {
            target: PasteTarget::Composer,
            call: None,
            editing: None,
            owner: None,
        });
        assert!(reading.focus.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_clipboard_completion_does_not_follow_a_closed_prompt_but_a_fresh_one_does() {
        use super::super::{Got, Key, KeyCode, Options, Size, Start};
        use wisp_protocol::{Ends, SecretDestination, SecretRequestEnd};
        use wisp_render::theme::glyphs::GlyphSet;
        use wisp_render::theme::{Depth, Mode, Theme};

        let ask = |call_id: &str| AgentEvent::SecretRequested {
            call_id: call_id.to_owned(),
            id: None,
            asked_by: None,
            destination: Some(SecretDestination {
                server: "fixture".into(),
                command: None,
            }),
            name: "Fixture field".into(),
            reason: "Fill the fixture".into(),
            show: Ends { start: 0, end: 0 },
        };
        for how in [SecretRequestEnd::Stopped, SecretRequestEnd::Withdrawn] {
            let mut options = Options::new(Theme::new(Mode::Dark, Depth::None), GlyphSet::Unicode);
            options.code = Start::Stalled;
            let (commands, mut sent) = tokio::sync::mpsc::channel(16);
            let mut p = Presenter::with_size(
                Size {
                    width: 80,
                    height: 30,
                },
                crate::app::fixture::endpoint_facts(),
                commands,
                options,
            );
            while sent.try_recv().is_ok() {}
            let start = Duration::from_secs(1);
            let after_drop = Duration::from_secs(3);
            let work = |focus| Reading {
                focus: Some(focus),
                since: start,
                clipboard: true,
                shown: false,
                quiet: true,
            };
            let id = InputId("queued".into());
            p.event(&AgentEvent::InputAccepted {
                id: id.clone(),
                mode: wisp_protocol::DeliveryMode::Queue,
                text: "queued message".into(),
                opening: false,
                front: false,
                images: vec![],
                replaces: None,
                held: false,
                from: None,
                checklist_spans: vec![],
            });
            assert!(
                p.inputs
                    .start_editing(id, crate::widgets::composer::Saved::from_text("draft"))
            );
            p.reading = Some(work(p.focus(start)));
            p.cancel_edit();
            p.apply_reading(Got::Pasted("stale-fixture".into()), start);
            assert_eq!(p.composer.text(), "draft");
            p.composer.clear();
            p.event(&ask("first"));
            let first = p.focus(start);
            assert_eq!(first.target, PasteTarget::Layer(Layer::StepIn));
            p.reading = Some(work(first));
            p.event(&AgentEvent::SecretRequestClosed {
                call_id: "first".into(),
                how,
            });
            assert!(p.secret_ends_drop(Key::plain(KeyCode::Enter)));
            assert!(!p.secret_drops_input(after_drop));
            p.apply_reading(Got::Pasted("stale-fixture".into()), after_drop);
            assert!(p.composer.is_blank() && !p.secret_field.filled());
            assert!(sent.try_recv().is_err());

            p.event(&ask("second"));
            let second = p.focus(after_drop);
            assert_eq!(second.target, PasteTarget::Layer(Layer::StepIn));
            p.reading = Some(work(second.clone()));
            p.event(&ask("third"));
            p.apply_reading(Got::Pasted("stale-fixture".into()), after_drop);
            assert!(p.composer.is_blank() && !p.secret_field.filled());
            assert!(sent.try_recv().is_err());
            let third = p.focus(after_drop);
            assert_ne!(third, second);
            p.reading = Some(work(third));
            p.apply_reading(Got::Pasted("fresh-fixture".into()), after_drop);
            assert!(p.composer.is_blank() && p.secret_field.filled());
            assert!(sent.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_agents_chat_keeps_its_keys_once_painted_while_a_prompt_waits() {
        use super::super::agents::AgentChat;
        use super::super::{Key, KeyCode, Options, Size, Start};
        use wisp_protocol::{Ends, SecretDestination};
        use wisp_render::theme::glyphs::GlyphSet;
        use wisp_render::theme::{Depth, Mode, Theme};

        let mut options = Options::new(Theme::new(Mode::Dark, Depth::None), GlyphSet::Unicode);
        options.code = Start::Stalled;
        let (commands, _sent) = tokio::sync::mpsc::channel(16);
        let mut p = Presenter::with_size(
            Size {
                width: 80,
                height: 30,
            },
            crate::app::fixture::endpoint_facts(),
            commands,
            options,
        );
        p.event(&AgentEvent::SecretRequested {
            call_id: "first".to_owned(),
            id: None,
            asked_by: None,
            destination: Some(SecretDestination {
                server: "fixture".into(),
                command: None,
            }),
            name: "Fixture field".into(),
            reason: "Fill the fixture".into(),
            show: Ends { start: 0, end: 0 },
        });
        p.interruption.active = true;
        p.chat = Some(AgentChat {
            path: AgentPath::new("/coder"),
        });
        let at = Duration::from_secs(1);
        let key = Input::Key(Key::plain(KeyCode::Esc));
        assert!(p.drops_interrupted_input(&key, Instant::now(), at));
        p.section_focus_painted(at, Instant::now());
        assert_eq!(p.focus(at).target, PasteTarget::Chat);
        assert!(p.interruption.active);
        assert!(!p.drops_interrupted_input(&key, Instant::now(), at));
    }
}
