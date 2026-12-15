pub(crate) mod mini;
pub use mini::{UsageCandidate, fit_mini, mini_candidates, warning_rows};

use wisp_protocol::plan_usage::{UsageScope, UsageState, UsageWindow, WINDOWS};

use crate::chrome::context::{MeterLevel, WARNING_FROM_PERCENT, cell_bar};
use crate::markdown::Layout;
use crate::styled::{Look, StyledSpan};
use crate::theme::glyphs::Glyphs;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetTime {
    pub short: String,
}

pub fn percent(value: wisp_protocol::plan_usage::Percent) -> String {
    let value = value.value();
    if value.fract() == 0.0 {
        format!("{value:.0}%")
    } else {
        format!("{value}%")
    }
}

pub(super) const OVER_FROM_PERCENT: u64 = 90;

pub fn severity(window: &UsageWindow) -> MeterLevel {
    match window.used_percent.map(|p| p.value()) {
        Some(p) if p >= OVER_FROM_PERCENT as f64 => MeterLevel::Over,
        Some(p) if p >= WARNING_FROM_PERCENT as f64 => MeterLevel::Warning,
        _ => MeterLevel::Calm,
    }
}

pub fn gauge(
    window: &UsageWindow,
    cells: usize,
    look: Look,
    layout: Layout,
) -> Option<Vec<StyledSpan>> {
    let percent = window.used_percent?.value();
    let hundredths = ((percent * 100.0) as u64).max(u64::from(percent > 0.0));
    let glyphs = Glyphs::of(layout.glyphs);
    Some(cell_bar(hundredths, 10_000, cells, look, &glyphs))
}

pub fn is_stale(state: &UsageState, window: &UsageWindow, now: i64) -> bool {
    state.stale || window.stale(now)
}

pub(crate) const UNKNOWN_USAGE: &str = "unknown";

pub(crate) fn window_names(window: &UsageWindow) -> Option<(&'static str, &'static str)> {
    let (_, short, long) = WINDOWS.into_iter().find(|(seconds, ..)| {
        window.scope == UsageScope::All && window.duration_seconds == Some(*seconds)
    })?;
    Some((short, long))
}

pub fn reset(window: &UsageWindow, time: impl Fn(i64) -> String) -> String {
    window.resets_at.map_or_else(
        || "reset time unavailable".into(),
        |at| format!("resets {}", time(at)),
    )
}

#[cfg(test)]
#[path = "plan_usage/tests.rs"]
mod page_tests;
