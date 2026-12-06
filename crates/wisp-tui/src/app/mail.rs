use std::collections::BTreeMap;

use wisp_protocol::{InputId, MailFrom, MailKind, TurnOutcome};
use wisp_render::transcript::Transcript;

#[derive(Clone, Debug, Default)]
pub(crate) struct MailBook {
    mail: Vec<Mailed>,
    drawn: BTreeMap<InputId, Option<usize>>,
}

#[derive(Clone, Debug)]
struct Mailed {
    id: InputId,
    from: MailFrom,
    text: String,
    delivered: bool,
}

impl MailBook {
    pub(crate) fn accepted(
        &mut self,
        id: &InputId,
        from: &MailFrom,
        text: &str,
        idle: bool,
        transcript: &mut Transcript,
    ) {
        if from.kind == MailKind::Question && !from.wake {
            return;
        }
        if let Some(m) = self.mail.iter_mut().find(|m| &m.id == id) {
            if !self.drawn.contains_key(id) {
                text.clone_into(&mut m.text);
            }
        } else {
            self.mail.push(Mailed {
                id: id.clone(),
                from: from.clone(),
                text: text.to_owned(),
                delivered: false,
            });
        }
        if idle && from.kind != MailKind::Question {
            self.draw(id, transcript);
        }
    }

    pub(crate) fn delivered(&mut self, ids: &[InputId], transcript: &mut Transcript) {
        for id in ids {
            if let Some(m) = self.mail.iter_mut().find(|m| &m.id == id) {
                m.delivered = true;
            }
            self.draw(id, transcript);
        }
    }

    pub(crate) fn ended(&mut self, outcome: &TurnOutcome, transcript: &mut Transcript) {
        if matches!(outcome, TurnOutcome::Completed { .. }) {
            self.mail.retain(|m| !m.delivered);
        } else {
            self.mail.iter_mut().for_each(|m| m.delivered = false);
        }
        let ids: Vec<InputId> = self
            .mail
            .iter()
            .filter(|m| m.from.kind != MailKind::Question)
            .map(|m| m.id.clone())
            .collect();
        for id in &ids {
            self.draw(id, transcript);
        }
    }

    pub(crate) fn waiting(&self) -> usize {
        self.mail
            .iter()
            .filter(|m| !m.delivered && m.from.kind != MailKind::Question)
            .count()
    }

    pub(crate) fn waking(&self) -> bool {
        self.mail
            .iter()
            .any(|m| !m.delivered && m.from.wake && m.from.kind != MailKind::Question)
    }

    pub(crate) fn seed(&mut self, drawn: BTreeMap<InputId, Option<usize>>) {
        for (id, cell) in drawn {
            self.drawn.entry(id).or_insert(cell);
        }
    }

    pub(crate) fn drawn(self) -> BTreeMap<InputId, Option<usize>> {
        self.drawn
    }

    pub(crate) fn cut(&mut self, cells: usize) {
        for cell in self.drawn.values_mut() {
            cell.take_if(|cell| *cell >= cells);
        }
    }

    pub(crate) fn take(&mut self, id: &InputId) -> Option<usize> {
        self.drawn.get_mut(id)?.take()
    }

    pub(crate) fn clear(&mut self) {
        self.mail.clear();
    }

    fn draw(&mut self, id: &InputId, transcript: &mut Transcript) {
        if let Some(m) = self.mail.iter().find(|m| &m.id == id)
            && !self.drawn.contains_key(id)
        {
            let cell = if m.from.kind == MailKind::Question {
                transcript.answer_given(m.from.mail.as_str());
                None
            } else {
                Some(transcript.mail(&m.from, &m.text))
            };
            self.drawn.insert(id.clone(), cell);
        }
    }
}
