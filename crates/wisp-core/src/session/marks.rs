use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use wisp_protocol::log::{FeatureState, Letters, LogEvent, LogRecord};
use wisp_protocol::{AgentPath, Feature, InputId, TurnOutcome, WINDOW_INPUT_ID_PREFIX};

use super::SessionLog;
use crate::agent::view::visit_input_ids;
use crate::resume::{
    FeatureFact, ModelRow, feature_state, input_rewrite, input_rows, model_row, visit_delivered_ids,
};

const TURNS: usize = 10;
const BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputRows {
    accepted: u64,
    latest: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Compaction {
    seq: u64,
    turn: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct End {
    after: u64,
    turn: u64,
    eligible: bool,
    rows: Option<usize>,
    settings: Option<u64>,
    run: Option<u64>,
    compacted: Option<Compaction>,
    before_next: Option<Compaction>,
}

#[derive(Debug, PartialEq, Eq)]
struct Wait {
    rows: InputRows,
    first: u64,
    last: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct SearchMark {
    seq: u64,
    model: Option<u64>,
    reset: Option<u64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Marks {
    inputs: BTreeMap<InputId, (InputRows, Option<usize>)>,
    letters: BTreeMap<InputId, InputRows>,
    waits: Vec<Wait>,
    settings: Option<u64>,
    features: BTreeMap<(String, String), BTreeMap<Feature, u64>>,
    search: BTreeMap<String, SearchMark>,
    settings_model: Option<u64>,
    turn_model: Option<(u64, bool)>,
    renames: BTreeMap<AgentPath, Vec<u64>>,
    run: Option<u64>,
    compacted: Option<Compaction>,
    questions: BTreeSet<(u64, String)>,
    turn_started: bool,
    ends: Vec<End>,
    window_id: Option<InputId>,
    rewrites: BTreeMap<InputId, u64>,
    crossing_rewrites: Vec<(u64, u64)>,
}

#[derive(Debug, Default)]
pub(crate) struct TailNow<'a> {
    pub(crate) agents: &'a [&'a AgentPath],
    pub(crate) pairs: &'a [(&'a str, &'a str)],
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tail {
    pub(crate) ranges: Vec<Range<u64>>,
    pub(crate) before: u64,
    pub(crate) run: Option<u64>,
    pub(crate) window_id: Option<InputId>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PageRanges {
    pub(crate) tail: Tail,
    pub(crate) letters: Vec<Range<u64>>,
}

enum Reach<'ends> {
    End(&'ends End),
    All,
    Ineligible(usize),
}

impl End {
    fn usable(&self) -> bool {
        self.eligible && self.rows.is_some()
    }
}

impl Marks {
    #[cfg(all(test, unix))]
    pub(super) fn input_rows_for_test(&self, id: &InputId) -> Option<(u64, u64)> {
        let (rows, _) = self.inputs.get(id)?;
        Some((rows.accepted, rows.latest))
    }

    #[cfg(all(test, unix))]
    pub(super) fn waits_for_test(&self, accepted: u64) -> usize {
        self.waits
            .iter()
            .filter(|wait| wait.rows.accepted == accepted)
            .count()
    }

    #[cfg(all(test, unix))]
    pub(super) fn omit_waits_for_test(&mut self, id: &InputId) {
        if let Some(letter) = self.letters.get(id) {
            for wait in &mut self.waits {
                if wait.rows.accepted == letter.accepted {
                    wait.last = 0;
                }
            }
        }
    }

    pub(super) fn see(&mut self, seq: u64, event: &LogEvent) {
        visit_input_ids(event, |id| self.window_id(id));
        for input in input_rows(event) {
            if let Some((rows, _)) = self.inputs.get_mut(&input.id) {
                rows.latest = seq;
            }
            if let Some(rows) = self.letters.get_mut(&input.id) {
                rows.latest = seq;
            }
        }
        visit_delivered_ids(event, |id| {
            if let Some(note) = self.rewrites.remove(id)
                && self.ends.last().is_some_and(|end| note < end.after)
            {
                self.crossing_rewrites.push((seq, note));
            }
        });
        self.feature(seq, event);
        if let Some(id) = input_rewrite(event) {
            self.rewrites.insert(id.clone(), seq);
        }
        match event {
            LogEvent::InputAccepted { id, .. } => {
                let rows = InputRows {
                    accepted: seq,
                    latest: seq,
                };
                self.inputs.insert(id.clone(), (rows, None));
                let mut letter = Letters::default();
                letter.see(event);
                if letter.holds(id) {
                    self.letters.entry(id.clone()).or_insert(rows);
                }
            }
            LogEvent::SessionResumed { .. } => self.run = Some(seq),
            LogEvent::AgentRenamed { agent, to, .. } => self.rename(seq, agent, to),
            LogEvent::ContextCompacted { turn, .. } => {
                let turn = turn.unwrap_or_else(|| self.ends.last().map_or(0, |end| end.turn));
                self.compacted = Some(Compaction { seq, turn });
                if !self.turn_started
                    && let Some(end) = self.ends.last_mut()
                {
                    end.before_next = self.compacted;
                }
            }
            LogEvent::TurnStarted { .. } => self.turn_started = true,
            LogEvent::QuestionAsked { turn, call_id, .. } => {
                self.questions.insert((*turn, call_id.clone()));
            }
            LogEvent::QuestionClosed { turn, call_id, .. } => {
                self.questions.remove(&(*turn, call_id.clone()));
            }
            LogEvent::TurnEnded { turn, outcome, .. } => {
                self.turn_started = false;
                self.ends.push(End {
                    after: seq + 1,
                    turn: *turn,
                    eligible: matches!(outcome, TurnOutcome::Completed { .. })
                        && self.questions.is_empty(),
                    rows: None,
                    settings: self.settings,
                    run: self.run,
                    compacted: self.compacted,
                    before_next: None,
                });
            }
            LogEvent::Rewound { to, point, .. } => {
                let dropped = to.saturating_add(1);
                self.ends
                    .retain(|end| end.turn < point.turn() && end.after <= dropped);
                let after = self.ends.last().map_or(0, |end| end.after);
                self.waits
                    .truncate(self.waits.partition_point(|wait| wait.first <= after));
                for (_, row) in self.inputs.values_mut() {
                    *row = None;
                }
                self.questions.retain(|(turn, _)| *turn < point.turn());
                self.turn_started = false;
                if self.compacted.is_some_and(|mark| mark.seq >= dropped) {
                    self.compacted = self.ends.last().and_then(|end| {
                        end.before_next
                            .filter(|mark| mark.seq < dropped)
                            .or(end.compacted)
                    });
                }
            }
            _ => {}
        }
    }

    fn window_id(&mut self, id: &InputId) {
        let number =
            |id: &InputId| InputId::highest_numbered(WINDOW_INPUT_ID_PREFIX, [id.as_str()]);
        if number(id) > self.window_id.as_ref().map_or(0, number) {
            self.window_id = Some(id.clone());
        }
    }

    fn feature(&mut self, seq: u64, event: &LogEvent) {
        match model_row(event) {
            ModelRow::Settings(_, shown) => {
                self.settings_model = Some(seq);
                if shown {
                    self.settings = Some(seq);
                }
            }
            ModelRow::Turn(model) => self.turn_model = Some((seq, model.is_some())),
            _ => {}
        }
        match feature_state(event) {
            Some(FeatureFact::Pair {
                feature,
                endpoint: Some(endpoint),
                model,
                ..
            }) => {
                self.features
                    .entry((endpoint.to_owned(), model.to_owned()))
                    .or_default()
                    .insert(feature, seq);
            }
            Some(FeatureFact::Search {
                endpoint,
                state: FeatureState::FallenBack,
            }) => {
                let (model, reset) = match self.turn_model {
                    Some((turn, true)) => (Some(turn), None),
                    turn => (self.settings_model, turn.map(|(seq, _)| seq)),
                };
                self.search
                    .insert(endpoint.to_owned(), SearchMark { seq, model, reset });
            }
            _ => {}
        }
    }

    fn rename(&mut self, seq: u64, from: &AgentPath, to: &AgentPath) {
        if from != to {
            let moved: Vec<_> = self
                .renames
                .keys()
                .filter_map(|path| path.moved(from, to).map(|new| (path.clone(), new)))
                .collect();
            for (old, new) in moved {
                if let Some(seqs) = self.renames.remove(&old) {
                    self.renames.entry(new).or_default().extend(seqs);
                }
            }
        }
        self.renames.entry(to.clone()).or_default().push(seq);
    }

    pub(super) fn close_end<'a>(&mut self, waiting: impl Iterator<Item = &'a InputId>) {
        let mut complete = true;
        let mut inputs = std::mem::take(&mut self.inputs);
        self.inputs = waiting
            .filter_map(|id| match inputs.remove_entry(id) {
                Some(entry) => Some(entry),
                None => {
                    complete = false;
                    None
                }
            })
            .collect();
        if complete {
            self.capture_rows();
        }
    }

    fn capture_rows(&mut self) {
        let Some((end, older)) = self.ends.split_last_mut() else {
            return;
        };
        if end.rows.is_some() {
            return;
        }
        let previous = older.last().map(|end| end.after);
        let mut first = self.waits.len();
        for (rows, index) in self.inputs.values_mut() {
            let row = match index.and_then(|index| self.waits.get_mut(index)) {
                Some(wait) if wait.rows == *rows && Some(wait.last) == previous => {
                    wait.last = end.after;
                    *index
                }
                _ => {
                    let row = self.waits.len();
                    self.waits.push(Wait {
                        rows: *rows,
                        first: end.after,
                        last: end.after,
                    });
                    *index = Some(row);
                    Some(row)
                }
            };
            first = first.min(row.unwrap_or(first));
        }
        end.rows = Some(first);
    }

    pub(super) fn seed<'a>(
        records: &[LogRecord],
        next: u64,
        waiting: impl Iterator<Item = &'a InputId>,
    ) -> Option<Self> {
        if u64::try_from(records.len()).ok()? != next
            || (0..next)
                .zip(records)
                .any(|(seq, record)| seq != record.seq)
        {
            return None;
        }
        let mut last_of = BTreeMap::new();
        let mut restored: BTreeMap<_, _> = waiting.map(|id| (id, None)).collect();
        let mut ordinary = BTreeMap::new();
        let mut letters = BTreeMap::new();
        for record in records {
            match &record.event {
                LogEvent::SessionResumed { .. } => ordinary.clear(),
                LogEvent::InputAccepted { id, from, .. } => {
                    if from.is_some() {
                        ordinary.remove(id);
                        letters.insert(id, record.seq);
                    } else {
                        letters.remove(id);
                        ordinary.insert(id, record.seq);
                    }
                    if let Some(accepted) = restored.get_mut(id) {
                        *accepted = Some(record.seq);
                    }
                }
                event => visit_delivered_ids(event, |id| {
                    if let Some(&accepted) = ordinary.get(id).or_else(|| letters.get(id)) {
                        last_of.insert(accepted, record.seq);
                    }
                }),
            }
        }
        let restored: BTreeSet<_> = restored.into_values().flatten().collect();
        let mut marks = Self::default();
        for record in records {
            let seq = record.seq;
            marks.see(seq, &record.event);
            match &record.event {
                LogEvent::InputAccepted { id, .. }
                    if !last_of.contains_key(&seq) && !restored.contains(&seq) =>
                {
                    marks.inputs.remove(id);
                }
                LogEvent::TurnEnded { .. } => marks.capture_rows(),
                LogEvent::SessionResumed { .. } => marks.inputs.retain(|_, (rows, _)| {
                    restored.contains(&rows.accepted)
                        || last_of.get(&rows.accepted).is_some_and(|&last| last > seq)
                }),
                event => visit_delivered_ids(event, |id| {
                    if marks.inputs.get(id).is_some_and(|(rows, _)| {
                        last_of.get(&rows.accepted) == Some(&seq)
                            && !restored.contains(&rows.accepted)
                    }) {
                        marks.inputs.remove(id);
                    }
                }),
            }
        }
        Some(marks)
    }

    fn waiting(&self, end: &End) -> impl Iterator<Item = InputRows> {
        self.waits[end.rows.unwrap_or(self.waits.len())..]
            .iter()
            .take_while(|wait| wait.first <= end.after)
            .filter(|wait| {
                #[cfg(test)]
                super::count_read(|count| count.waiting += 1);
                wait.last >= end.after
            })
            .map(|wait| wait.rows)
    }

    fn reach(
        &self,
        log: &SessionLog,
        mut edge: usize,
        cut: u64,
        floor: Option<Compaction>,
    ) -> Option<Reach<'_>> {
        let mut first_shown = self.ends.get(edge)?.turn;
        let mut chosen = None;
        for i in 0..TURNS {
            let Some(index) = edge.checked_sub(1) else {
                return Some(Reach::All);
            };
            let end = &self.ends[index];
            let bytes = log.store().bytes(log.id(), end.after..cut)?;
            if i != 0 && (bytes > BYTES || floor.is_some_and(|mark| first_shown < mark.turn)) {
                break;
            }
            edge = index;
            first_shown = end.turn;
            if end.usable() {
                chosen = Some(end);
            }
        }
        Some(chosen.map_or(Reach::Ineligible(edge), Reach::End))
    }

    pub(super) fn tail(&self, log: &SessionLog, cut: u64, now: &TailNow<'_>) -> Option<Tail> {
        let edge = self
            .ends
            .partition_point(|end| end.after <= cut)
            .checked_sub(1)?;
        let Reach::End(end) = self.reach(log, edge, cut, self.compacted)? else {
            return None;
        };
        self.span(log, Some(end), log.next_seq(), now)
    }

    pub(super) fn earlier(&self, log: &SessionLog, before: u64) -> Result<Option<PageRanges>, ()> {
        let Ok(index) = self.ends.binary_search_by_key(&before, |end| end.turn) else {
            return Ok(None);
        };
        let end = &self.ends[index];
        if !end.usable() {
            return Ok(None);
        }
        let start = match self.reach(log, index, end.after, None).ok_or(())? {
            Reach::End(start) => Some(start),
            Reach::All => None,
            Reach::Ineligible(edge) => self.ends[..edge].iter().rfind(|end| end.usable()),
        };
        let span = self
            .span(log, start, end.after, &TailNow::default())
            .ok_or(())?;
        let mut letters = Vec::with_capacity(2 * self.letters.len());
        for rows in self.letters.values() {
            #[cfg(test)]
            super::count_read(|count| count.letters += 1);
            letters.extend([rows.accepted, rows.latest]);
        }
        letters.sort_unstable();
        letters.dedup();
        Ok(Some(PageRanges {
            tail: span,
            letters: letters.into_iter().map(|seq| seq..seq + 1).collect(),
        }))
    }

    fn span(
        &self,
        log: &SessionLog,
        end: Option<&End>,
        cut: u64,
        now: &TailNow<'_>,
    ) -> Option<Tail> {
        let start = end.map_or(0, |end| end.after);
        let mut lookups = BTreeSet::new();
        if let Some(end) = end {
            lookups.extend(
                self.waiting(end)
                    .flat_map(|rows| [rows.accepted, rows.latest]),
            );
            lookups.extend(end.settings);
        }
        let first = self
            .crossing_rewrites
            .partition_point(|&(delivery, _)| delivery < start);
        let last = self
            .crossing_rewrites
            .partition_point(|&(delivery, _)| delivery < cut);
        lookups.extend(
            self.crossing_rewrites[first..last]
                .iter()
                .map(|&(_, note)| note),
        );
        let mut search_sources = BTreeSet::new();
        for &(endpoint, model) in now.pairs {
            if let Some(search) = self.search.get(endpoint) {
                lookups.insert(search.seq);
                search_sources.insert(search.model?);
                search_sources.extend(search.reset);
            }
            if let Some(features) = self.features.get(&(endpoint.to_owned(), model.to_owned())) {
                lookups.extend(features.values().copied().filter(|&seq| seq < start));
            }
        }
        let mut paths = BTreeSet::new();
        for &agent in now.agents {
            let mut path = Some(agent.clone());
            while let Some(at) = path.filter(|at| paths.insert(at.clone())) {
                if let Some(renames) = self.renames.get(&at) {
                    #[cfg(test)]
                    super::count_read(|count| count.renames += renames.len());
                    lookups.extend(renames.iter().copied().filter(|&seq| seq < start));
                }
                path = at.parent();
            }
        }
        let mut source_bytes_left = BYTES;
        for seq in search_sources.range(..start).copied() {
            if lookups.insert(seq) {
                let bytes = log.store().bytes(log.id(), seq..seq + 1)?;
                source_bytes_left = source_bytes_left.checked_sub(bytes)?;
            }
        }
        let mut ranges: Vec<_> = lookups
            .into_iter()
            .filter(|&seq| seq < start)
            .map(|seq| seq..seq + 1)
            .collect();
        ranges.push(start..cut);
        Some(Tail {
            ranges,
            before: end.map_or(0, |end| end.turn),
            run: end.and_then(|end| end.run),
            window_id: self.window_id.clone(),
        })
    }
}
