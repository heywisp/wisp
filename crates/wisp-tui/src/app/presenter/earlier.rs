use std::collections::BTreeMap;
use std::future::pending;

use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::Instant;
use wisp_contain::contain;
use wisp_protocol::{
    AgentEvent, ClientCommand, InputId, RejectKind, RequestId, RewindPoint, SessionView,
};
use wisp_render::transcript::{NoticeId, Transcript, View as TranscriptView, copy};

use super::Presenter;
use crate::app::resumed::{EARLIER_UNREAD_REASON, Folded, fold};
use crate::app::view::Source;

#[derive(Default)]
pub(super) struct Earlier {
    pub(super) parts: Vec<Transcript>,
    letters: Vec<BTreeMap<InputId, Option<usize>>>,
    marker: Option<(usize, NoticeId)>,
    opened: Option<u64>,
    cursor: Option<u64>,
    asked: Option<RequestId>,
    folding: Option<(RequestId, JoinHandle<Option<Folded>>)>,
}

impl Presenter {
    pub(super) fn opened_tail(&mut self, view: &SessionView) {
        if view.earlier.is_some() {
            let cell = self.transcript.cells().len();
            let notice = self.transcript.replace_notice(None, copy::EARLIER_HISTORY);
            if let Some(cursor) = view.page_cursor() {
                self.earlier = Earlier {
                    marker: Some((cell, notice)),
                    opened: Some(cursor),
                    cursor: Some(cursor),
                    ..Earlier::default()
                };
            }
        }
    }

    pub(super) fn marked(&mut self) {
        let floor = self
            .earlier
            .marker
            .and_then(|(cell, _)| self.view.item_of(cell));
        self.view.set_floor(floor);
    }

    fn set_marker(&mut self, line: &str) {
        if let Some((_, notice)) = &mut self.earlier.marker {
            *notice = self.transcript.replace_notice(Some(*notice), line);
            self.frames.mark();
        }
    }

    pub(super) fn ask_earlier(&mut self) {
        let Some(before) = self.earlier.cursor.filter(|_| self.earlier.asked.is_none()) else {
            return;
        };
        let request = self.next_request();
        if self.commands.as_ref().is_some_and(|commands| {
            commands
                .try_send(ClientCommand::DescribeEarlier { request, before })
                .is_ok()
        }) {
            self.earlier.asked = Some(request);
            self.set_marker(copy::EARLIER_LOADING);
        }
    }

    pub(super) fn earlier_event(&mut self, event: AgentEvent) -> Option<AgentEvent> {
        match event {
            AgentEvent::HistoryPage { answers, view } => {
                if self.earlier.asked == Some(answers) && self.earlier.folding.is_none() {
                    self.fold_off(answers, view);
                }
            }
            AgentEvent::Rejected {
                request: Some(request),
                reason,
                kind,
                ..
            } if self.earlier.asked == Some(request) => {
                self.earlier.asked = None;
                self.set_marker(refusal_line(kind.as_ref(), &reason));
            }
            event => return Some(event),
        }
        None
    }

    fn fold_off(&mut self, request: RequestId, view: SessionView) {
        let at = self.at(Instant::now());
        let facts = self.facts.clone();
        let glyphs = self.glyphs;
        let transcript = self.agent_models.fresh();
        let task = fold_task(move || fold(&view, &facts, glyphs, transcript, at));
        self.earlier.folding = Some((request, task));
    }

    pub(super) fn fold_done(&mut self, request: RequestId, result: Option<Folded>) {
        self.earlier.folding = None;
        if self.earlier.asked == Some(request) {
            self.earlier.asked = None;
            match result {
                Some(folded) => self.page_landed(folded),
                None => self.set_marker(copy::EARLIER_FAILED),
            }
        }
    }

    fn page_landed(
        &mut self,
        Folded {
            mut transcript,
            letters,
            cursor,
        }: Folded,
    ) {
        transcript.set_view(passive_view(self.transcript.view()));
        let part = self.earlier.parts.len();
        let cells = transcript.cells().len();
        self.earlier.parts.push(transcript);
        let mut hide = Vec::new();
        for id in letters.keys() {
            for (part, newer) in self.earlier.letters.iter_mut().enumerate() {
                if let Some(cell) = newer.get_mut(id).and_then(Option::take)
                    && let Some(item) = self.view.find(&Source::Earlier { part, cell })
                {
                    hide.push(item);
                }
            }
            if let Some(cell) = self.inputs.mail_taken(id)
                && let Some(item) = self.view.item_of(cell)
            {
                hide.push(item);
            }
        }
        self.inputs
            .seed_mail(letters.keys().map(|id| (id.clone(), None)).collect());
        self.earlier.letters.push(letters);
        let at = self.at(Instant::now());
        let shift = self.with_main_paint(at, |view, paint| view.land(part, cells, &hide, paint));
        if self.chat.is_none() && self.pager.is_none() {
            self.select.moved(&shift);
        }
        if let Some(opener) = &mut self.opener {
            opener.moved(&shift);
        }
        self.earlier.cursor = cursor;
        self.set_marker(copy::EARLIER_HISTORY);
        if cursor.is_none() {
            if let Some(item) = self
                .earlier
                .marker
                .and_then(|(cell, _)| self.view.item_of(cell))
            {
                self.view.hide(item);
            }
            self.view.set_floor(None);
        }
    }
}

impl Earlier {
    pub(super) async fn folded(&mut self) -> (RequestId, Option<Folded>) {
        match &mut self.folding {
            Some((request, task)) => (*request, task.await.ok().flatten()),
            None => pending().await,
        }
    }

    pub(super) fn rewinds_to(&self, to: &RewindPoint) -> bool {
        self.opened.is_none_or(|opened| to.turn() > opened)
    }
}

pub(super) fn passive_view(view: TranscriptView) -> TranscriptView {
    TranscriptView {
        mouse: false,
        ..view
    }
}

fn fold_task(fold: impl FnOnce() -> Folded + Send + 'static) -> JoinHandle<Option<Folded>> {
    spawn_blocking(move || contain(fold).ok())
}

fn refusal_line(kind: Option<&RejectKind>, reason: &str) -> &'static str {
    match kind {
        Some(RejectKind::Other(kind)) if kind == "busy" => copy::EARLIER_BUSY,
        None if reason == EARLIER_UNREAD_REASON => copy::EARLIER_UNREAD,
        _ => copy::EARLIER_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;
    use wisp_contain::is_contained;

    use super::{Earlier, RequestId, fold_task};

    #[tokio::test]
    async fn a_panicking_fold_is_contained_and_completes_as_a_failed_page() {
        let (sent, seen) = oneshot::channel();
        let request = RequestId(1);
        let task = fold_task(move || {
            sent.send(is_contained()).unwrap();
            panic!("example fold failure");
        });
        let mut earlier = Earlier {
            folding: Some((request, task)),
            ..Earlier::default()
        };
        let (answer, page) = earlier.folded().await;
        assert_eq!(answer, request);
        assert!(seen.await.unwrap());
        assert!(page.is_none());
    }
}
