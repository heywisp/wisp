use std::collections::BTreeMap;
use std::future::pending;
use std::time::Duration;

use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::Instant;
use wisp_contain::contain;
use wisp_protocol::{
    AgentEvent, AgentPath, ClientCommand, InputId, REWIND_EARLIER, RejectKind, RequestId,
    RewindPoint, SessionView,
};
use wisp_render::theme::glyphs::Glyphs;
use wisp_render::transcript::{NoticeId, Transcript, View as TranscriptView, copy};

use super::Presenter;
use super::rewind::running_turn_line;
use crate::app::resumed::{EARLIER_UNREAD_REASON, Folded, fold};
use crate::app::view::Source;

#[derive(Default)]
pub(super) struct Earlier {
    pub(super) parts: Vec<Transcript>,
    letters: Vec<BTreeMap<InputId, Option<usize>>>,
    marker: Option<(usize, NoticeId)>,
    cursor: Option<u64>,
    pub(super) rewind: Option<RewindPoint>,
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
                    cursor: Some(cursor),
                    ..Earlier::default()
                };
            }
        }
    }

    fn marker_item(&self) -> Option<usize> {
        let (cell, _) = self.earlier.marker?;
        self.view.item_of(cell)
    }

    pub(super) fn marked(&mut self) {
        self.view.set_floor(self.marker_item());
    }

    fn set_marker(&mut self, line: &str) {
        if let Some((_, notice)) = &mut self.earlier.marker {
            *notice = self.transcript.replace_notice(Some(*notice), line);
            self.frames.mark();
        }
    }

    pub(super) fn ask_earlier(&mut self) -> bool {
        let Some(before) = self.earlier.cursor.filter(|_| self.earlier.asked.is_none()) else {
            return self.earlier.asked.is_some();
        };
        let request = self.next_request();
        let sent = self.commands.as_ref().is_some_and(|commands| {
            commands
                .try_send(ClientCommand::DescribeEarlier { request, before })
                .is_ok()
        });
        if sent {
            self.earlier.asked = Some(request);
            self.set_marker(copy::EARLIER_LOADING);
        }
        sent
    }

    pub(super) fn rewind_next(&mut self, at: Duration) {
        let Some(to) = self.earlier.rewind else {
            return;
        };
        if self.earlier.holds(&to) {
            self.earlier.rewind = None;
            self.rewind_from(&AgentPath::root(), to, at);
            return;
        }
        let loading = Glyphs::of(self.glyphs).fold(copy::EARLIER_LOADING);
        self.status.hint(&loading, at, None);
        if !self.ask_earlier() {
            self.rewind_dropped(REWIND_EARLIER);
        }
    }

    fn rewind_dropped(&mut self, reason: &str) {
        if self.earlier.rewind.take().is_some() {
            self.status.clear_hint();
            self.transcript.not_rewound(reason);
            self.frames.mark();
        }
    }

    pub(super) fn earlier_cut(&mut self, turn: u64) {
        let holder = (self.earlier.parts.iter().enumerate().rev())
            .find_map(|(part, transcript)| Some((part, transcript.turn_cell(turn)?)));
        if let Some((holder, cell)) = holder {
            for part in 0..holder {
                self.view.hide_earlier(part, 0);
            }
            self.view.hide_earlier(holder, cell);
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
                self.rewind_dropped(REWIND_EARLIER);
            }
            AgentEvent::TurnStarted { .. } => {
                self.rewind_dropped(running_turn_line(None));
                return Some(event);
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
                None => {
                    self.set_marker(copy::EARLIER_FAILED);
                    self.rewind_dropped(REWIND_EARLIER);
                }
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
            if let Some(item) = self.marker_item() {
                self.view.hide(item);
            }
            self.view.set_floor(None);
        }
        self.rewind_next(at);
    }
}

impl Earlier {
    pub(super) async fn folded(&mut self) -> (RequestId, Option<Folded>) {
        match &mut self.folding {
            Some((request, task)) => (*request, task.await.ok().flatten()),
            None => pending().await,
        }
    }

    pub(super) fn holds(&self, to: &RewindPoint) -> bool {
        self.cursor.is_none_or(|cursor| to.turn() > cursor)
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
