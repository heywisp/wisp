use std::collections::BTreeMap;
use std::future::pending;
use std::time::Duration;

use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::Instant;
use wisp_contain::contain;
use wisp_protocol::agents::BUSY_KIND;
use wisp_protocol::{
    AgentEvent, AgentPath, ClientCommand, InputId, REWIND_EARLIER, RejectKind, RequestId,
    RewindPoint, SessionView,
};
use wisp_render::theme::glyphs::Glyphs;
use wisp_render::transcript::{NoticeId, Transcript, copy};

use super::Presenter;
use super::rewind::running_turn_line;
use crate::app::highlight::pending_key;
use crate::app::pager::{Pager, RowCounts, Section};
use crate::app::resumed::{EARLIER_UNREAD_REASON, Folded, fold};
use crate::app::view::{CellId, Source};

#[derive(Default)]
pub(super) struct Earlier {
    pub(super) parts: Vec<Transcript>,
    pub(super) rows: Vec<RowCounts>,
    letters: Vec<BTreeMap<InputId, Option<usize>>>,
    marker: Option<(usize, NoticeId)>,
    cursor: Option<u64>,
    pub(super) rewind: Option<RewindPoint>,
    failed: bool,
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

    pub(super) fn marker_item(&self) -> Option<usize> {
        let (cell, _) = self.earlier.marker?;
        self.view.item_of(cell)
    }

    pub(super) fn marked(&mut self) {
        self.view.set_floor(self.marker_item());
    }

    fn set_marker(&mut self, line: &str) {
        if let Some((_, notice)) = &mut self.earlier.marker {
            *notice = self.transcript.replace_notice(Some(*notice), line);
            if let Some(pager) = self.pager.as_mut().filter(|pager| pager.is_transcript()) {
                pager.refresh();
            }
            self.frames.mark();
        }
    }

    pub(super) fn pager_asks(&mut self) {
        let searching = |pager: &Pager| pager.is_transcript() && pager.search().is_some();
        if self.pager.as_ref().is_some_and(searching) {
            self.ask_earlier();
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
            self.select.cancel_fold();
            let cut = |id: CellId| match id {
                CellId::Part { part, cell: at } => part < holder || (part == holder && at >= cell),
                CellId::Tail(_) => false,
            };
            if self
                .pager
                .as_ref()
                .and_then(Pager::reader_cell)
                .is_some_and(cut)
            {
                self.close_pager();
            }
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
        let transcript = self.agent_models.fresh().with_code(pending_key());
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
        transcript.set_view(self.transcript.view());
        if self.earlier.failed {
            transcript.code_failed();
        }
        let part = self.earlier.parts.len();
        let cells = transcript.cells().len();
        self.earlier.parts.push(transcript);
        self.earlier.rows.push(RowCounts::default());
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
            self.select.moved(|item| shift.item(item));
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
        if let Some(pager) = self.pager.as_mut().filter(|pager| pager.is_transcript()) {
            pager.landed(cells);
        }
        self.pager_asks();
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

    pub(super) fn code_failed(&mut self) {
        self.failed = true;
        self.parts.iter_mut().for_each(Transcript::code_failed);
    }

    pub(super) fn of<'a>(&'a self, tail: &'a Transcript, id: CellId) -> Option<&'a Transcript> {
        match id {
            CellId::Tail(_) => Some(tail),
            CellId::Part { part, .. } => self.parts.get(part),
        }
    }

    pub(super) fn of_mut<'a>(
        &'a mut self,
        tail: &'a mut Transcript,
        id: CellId,
    ) -> Option<&'a mut Transcript> {
        match id {
            CellId::Tail(_) => Some(tail),
            CellId::Part { part, .. } => self.parts.get_mut(part),
        }
    }

    pub(super) fn reading_mut<'a>(
        &'a mut self,
        tail: &'a mut Transcript,
        id: Option<CellId>,
    ) -> Option<&'a mut Transcript> {
        match id {
            Some(id) => self.of_mut(tail, id),
            None => Some(tail),
        }
    }

    pub(super) fn loading(&self) -> bool {
        self.asked.is_some()
    }

    pub(super) fn marker_cell(&self) -> Option<usize> {
        self.marker.map(|(cell, _)| cell)
    }

    pub(super) fn section(&self, part: Option<usize>) -> Option<usize> {
        let parts = self.parts.len();
        part.map_or(Some(parts), |part| parts.checked_sub(part + 1))
    }

    pub(super) fn pages<'a>(
        &'a mut self,
        tail: (&'a mut Transcript, &'a mut RowCounts),
    ) -> impl Iterator<Item = (&'a mut Transcript, &'a mut RowCounts)> {
        (self.parts.iter_mut().zip(self.rows.iter_mut()).rev()).chain([tail])
    }

    pub(super) fn sections<'a>(
        &'a mut self,
        tail: (&'a mut Transcript, &'a mut RowCounts),
    ) -> Vec<Section<'a>> {
        (self.pages(tail))
            .map(|(transcript, counts)| Section { transcript, counts })
            .collect()
    }

    pub(super) fn mark_of(&self, part: Option<usize>, cell: usize) -> usize {
        let before = self.section(part).unwrap_or_default();
        let older = self.parts.iter().rev().take(before);
        older
            .map(|transcript| transcript.cells().len())
            .sum::<usize>()
            + cell
    }
}

fn fold_task(fold: impl FnOnce() -> Folded + Send + 'static) -> JoinHandle<Option<Folded>> {
    spawn_blocking(move || contain(fold).ok())
}

fn refusal_line(kind: Option<&RejectKind>, reason: &str) -> &'static str {
    match kind {
        Some(RejectKind::Other(kind)) if kind == BUSY_KIND => copy::EARLIER_BUSY,
        None if reason == EARLIER_UNREAD_REASON => copy::EARLIER_UNREAD,
        _ => copy::EARLIER_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;
    use wisp_contain::is_contained;

    use super::{Earlier, RequestId, fold_task};
    use crate::app::fixture::transcript;

    #[test]
    fn a_cell_follows_every_older_part_and_the_tail_every_part() {
        let part = |cells: usize| {
            let mut transcript = transcript();
            for _ in 0..cells {
                transcript.replace_notice(None, "note");
            }
            transcript
        };
        let earlier = Earlier {
            parts: vec![part(2), part(3)],
            ..Earlier::default()
        };
        assert_eq!(earlier.section(Some(1)), Some(0));
        assert_eq!(earlier.section(Some(0)), Some(1));
        assert_eq!(earlier.section(None), Some(2));
        assert_eq!(earlier.section(Some(2)), None);
        assert_eq!(earlier.mark_of(Some(1), 1), 1);
        assert_eq!(earlier.mark_of(Some(0), 1), 3 + 1);
        assert_eq!(earlier.mark_of(None, 1), 5 + 1);
    }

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
