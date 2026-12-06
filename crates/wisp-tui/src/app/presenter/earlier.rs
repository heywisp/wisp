use wisp_protocol::{RewindPoint, SessionView};
use wisp_render::transcript::{NoticeId, copy};

use super::Presenter;

#[derive(Default)]
pub(super) struct Earlier {
    #[allow(dead_code, reason = "the next MR updates the marker in place")]
    marker: Option<(usize, NoticeId)>,
    opened: Option<u64>,
    #[allow(dead_code, reason = "the next MR requests pages from this cursor")]
    cursor: Option<u64>,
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
                };
            }
        }
    }
}

impl Earlier {
    pub(super) fn rewinds_to(&self, to: &RewindPoint) -> bool {
        self.opened.is_none_or(|opened| to.turn() > opened)
    }
}
