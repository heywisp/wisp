use super::*;
use crate::events::{End, Ending, turn_ended};
use crate::markdown::Layout;
use crate::styled::StyledLine;
use crate::testing::text;
use crate::text::width;
use crate::theme::glyphs::GlyphSet;
use crate::theme::{Depth, Mode, Theme};
use crate::transcript::copy;
use wisp_protocol::plan_usage::{Percent, PlanTier, PlanUsage, PlanUsageError, UsageScope};
use wisp_protocol::plan_usage::{UsageSource, UsageState};
const NOW: i64 = 1_893_508_000;

fn window(label: &str, value: Option<f64>, duration: u64) -> UsageWindow {
    UsageWindow {
        key: label.into(),
        label: label.into(),
        duration_seconds: Some(duration),
        scope: UsageScope::All,
        used_percent: value.map(|p| Percent::try_from(p).unwrap()),
        resets_at: Some(NOW + 8040),
        observed_at: NOW,
        source: UsageSource::UsageEndpoint,
    }
}

fn state(windows: Vec<UsageWindow>, tier: Option<PlanTier>) -> UsageState {
    let mut snapshot = PlanUsage::new(None, windows).unwrap();
    snapshot.plan_tier = tier;
    UsageState {
        snapshot: Some(snapshot),
        loading: false,
        stale: false,
        error: None,
    }
}

fn time(at: i64) -> ResetTime {
    let short = match at - NOW {
        93600 => "in 1d 2h · Wed 19:00",
        _ => "in 2h 14m · Tue 19:00",
    };
    ResetTime {
        short: short.into(),
    }
}

fn capture(rows: &[StyledLine], layout: Layout, theme: &Theme) -> String {
    for line in rows {
        let cells: usize = line
            .spans
            .iter()
            .map(|s| width(&s.text, layout.width_mode))
            .sum();
        assert!(
            cells <= layout.width,
            "{cells} > {}: {}",
            layout.width,
            text(std::slice::from_ref(line))
        );
    }
    let mut output = text(rows)
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    output.push_str("\nStyles:\n");
    for line in rows {
        let styles = theme
            .line(line)
            .spans
            .into_iter()
            .filter(|s| !s.content.trim().is_empty())
            .map(|span| format!("{:?}:{:?}", span.content, span.style))
            .collect::<Vec<_>>();
        output.push_str(&styles.join(" | "));
        output.push('\n');
    }
    output
}

#[test]
fn notices_and_mini_full_matrix() {
    let mut warning = state(
        vec![
            window("5-hour", Some(87.0), 18000),
            window("Weekly", Some(93.0), 604800),
        ],
        None,
    );
    warning.snapshot.as_mut().unwrap().windows[1].resets_at = Some(NOW + 93600);
    let mut stale = state(vec![window("5-hour", Some(42.0), 18000)], None);
    stale.snapshot.as_mut().unwrap().windows[0].observed_at -= 7200;
    let unavailable = UsageState {
        error: Some(PlanUsageError::Network),
        snapshot: None,
        stale: false,
        loading: false,
    };
    for columns in [40, 80, 120] {
        let mode = Mode::Dark;
        for glyphs in [GlyphSet::Unicode, GlyphSet::Ascii] {
            let layout = Layout::new(columns, glyphs);
            let theme = Theme::new(mode, Depth::TrueColor);
            let mut sections = vec![];
            let windows = &warning.snapshot.as_ref().unwrap().windows;
            sections.push(format!(
                "NOTICE\n{}",
                capture(
                    &warning_rows("claude-work", &windows[0], layout, time),
                    layout,
                    &theme
                )
            ));
            for (name, state) in [
                ("two-window", &warning),
                ("stale", &stale),
                ("unavailable", &unavailable),
            ] {
                let candidates = mini_candidates(state, "model", None, NOW, layout);
                for room in [
                    columns.saturating_sub(20),
                    columns.saturating_sub(40),
                    20,
                    8,
                ] {
                    let rows: Vec<_> = fit_mini(&candidates, room, layout).into_iter().collect();
                    sections.push(format!(
                        "MINI {name} ROOM {room}\n{}",
                        capture(&rows, layout, &theme)
                    ));
                }
            }
            insta::assert_snapshot!(
                format!("usage_{columns}_{mode:?}_{glyphs:?}"),
                sections.join("\n\n")
            );
        }
    }
}

#[test]
fn gauge_uses_brand_meter_scale_without_gold() {
    use crate::chrome::context::MeterLevel;
    use crate::styled::StyledSpan;
    use crate::theme::Token;
    for (value, level, token, bold, used) in [
        (0.0, MeterLevel::Calm, Token::TextMuted, false, 0),
        (0.004, MeterLevel::Calm, Token::TextMuted, false, 1),
        (74.99, MeterLevel::Calm, Token::TextMuted, false, 7),
        (75.0, MeterLevel::Warning, Token::Text, true, 7),
        (89.99, MeterLevel::Warning, Token::Text, true, 8),
        (90.0, MeterLevel::Over, Token::Error, false, 9),
        (99.999, MeterLevel::Over, Token::Error, false, 9),
        (100.0, MeterLevel::Over, Token::Error, false, 10),
    ] {
        let window = window("Weekly", Some(value), 604800);
        assert_eq!(severity(&window), level);
        let look = level.look();
        assert_eq!(look.fg, Some(token.into()));
        assert_eq!(look.bold, bold);
        for (glyphs, full, free) in [(GlyphSet::Unicode, "⣿", "⣀"), (GlyphSet::Ascii, "#", ".")]
        {
            let bar = gauge(&window, 10, look, Layout::new(80, glyphs)).unwrap();
            let runs = [
                StyledSpan::new(full.repeat(used), look),
                StyledSpan::new(free.repeat(10 - used), Token::TextFaint),
            ];
            let expected: Vec<_> = runs.into_iter().filter(|s| !s.text.is_empty()).collect();
            assert_eq!(bar, expected, "{value}");
        }
    }
}

#[test]
fn plan_usage_stays_out_of_the_transcript_as_root_and_child_events() {
    let event = wisp_protocol::AgentEvent::PlanUsageChanged {
        request: None,
        endpoint: "fictional".into(),
        state: state(
            vec![window("Weekly", Some(46.0), 604800)],
            Some(PlanTier::Pro),
        ),
    };
    for event in [
        event.clone(),
        wisp_protocol::AgentEvent::Agent {
            agent: wisp_protocol::AgentPath::new("/child"),
            event: Box::new(event),
        },
    ] {
        assert!(event.is_account_telemetry());
        let mut transcript = crate::transcript::Transcript::new(crate::transcript::Config {
            provider: "OpenAI".into(),
            cache_ttl: wisp_protocol::CacheTtl::OneHour,
            logging: true,
        });
        transcript.apply(&event, std::time::Duration::ZERO);
        let renderer = crate::markdown::Renderer::new(Layout::new(80, GlyphSet::Unicode));
        assert!(
            transcript
                .rows(&renderer, crate::transcript::Detail::Full)
                .is_empty()
        );
    }
}

#[test]
fn status_candidates_keep_only_relevant_windows_and_fit_atomically() {
    let mut model = window("Model", Some(99.99), 300);
    model.scope = UsageScope::Model("specific".into());
    let family = UsageWindow {
        scope: UsageScope::ModelFamily("Fable".into()),
        ..window("Fable weekly", Some(100.0), 604800)
    };
    let s = state(
        vec![window("Weekly", Some(46.0), 604800), model, family],
        None,
    );
    let layout = Layout::new(80, GlyphSet::Ascii);
    assert!(
        mini_candidates(&s, "claude-fable-5-2", None, NOW, layout)
            .iter()
            .all(|candidate| !text(std::slice::from_ref(&candidate.line)).contains("Fable"))
    );
    let mut collision = window("Unlisted weekly", Some(95.0), 604800);
    collision.scope = UsageScope::ModelFamily("claude".into());
    let mut projected = window("Fable weekly", Some(100.0), 604800);
    projected.scope = UsageScope::Model("claude-fable-5-2".into());
    for (provider, model, windows, shown) in [
        (None, "claude-fable-5-2", vec![collision.clone()], false),
        (
            Some("anthropic"),
            "claude-fable-5-2",
            vec![collision.clone()],
            false,
        ),
        (
            Some("anthropic"),
            "claude-fable-5-2",
            vec![collision, projected.clone()],
            true,
        ),
        (None, "claude-opus-5-5", vec![projected], false),
    ] {
        let candidates = mini_candidates(&state(windows, None), model, provider, NOW, layout);
        let line = candidates
            .first()
            .map(|c| text(std::slice::from_ref(&c.line)))
            .unwrap_or_default();
        assert_eq!(line.contains("Fable weekly"), shown, "{line}");
        assert!(!line.contains("Unlisted weekly"), "{line}");
    }
    let gemini = UsageWindow {
        scope: UsageScope::ModelFamily("gemini".into()),
        ..window("Gemini weekly", Some(95.0), 604800)
    };
    let gemini = state(vec![gemini], None);
    for (provider, warns) in [(None, false), (Some("gemini"), true)] {
        assert_eq!(
            mini_candidates(&gemini, "gemini-4-carbon", provider, NOW, layout)
                .iter()
                .any(|c| c.warns),
            warns
        );
    }
    let other = mini_candidates(&s, "other", None, NOW, layout);
    assert!(
        !text(
            &other
                .iter()
                .map(|candidate| candidate.line.clone())
                .collect::<Vec<_>>()
        )
        .contains("99.99")
    );
    let specific = mini_candidates(&s, "specific", None, NOW, layout);
    assert!(
        text(
            &specific
                .iter()
                .map(|candidate| candidate.line.clone())
                .collect::<Vec<_>>()
        )
        .contains("99.99% used")
    );
    for remaining in 0..80 {
        if let Some(line) = fit_mini(&specific, remaining, layout) {
            let shown = text(&[line]);
            assert!(width(&shown, layout.width_mode) <= remaining);
            assert!(shown.ends_with("/usage") || shown.ends_with("% used"));
            if shown.contains('%') {
                assert!(shown.contains("% used"));
            }
        }
    }
    let lines = |s: &UsageState, now: i64| {
        mini_candidates(s, "specific", None, now, layout)
            .into_iter()
            .map(|candidate| text(&[candidate.line]))
            .collect::<Vec<_>>()
    };
    let mut reset = window("Model", Some(99.99), 300);
    reset.resets_at = Some(NOW + 60);
    let mixed = state(vec![window("Weekly", Some(46.0), 604800), reset], None);
    assert!(
        lines(&mixed, NOW + 60)
            .iter()
            .all(|line| !line.contains("99.99"))
    );
    assert!(lines(&mixed, NOW + 60)[0].starts_with("week "));
    let alone = state(vec![mixed.snapshot.unwrap().windows[0].clone()], None);
    assert_eq!(lines(&alone, NOW + 60), ["stale /usage"]);
}

#[test]
fn rich_mini_marks_and_gauges_only_the_highest_window() {
    let s = state(
        vec![
            window("5-hour", Some(82.0), 18000),
            window("Weekly", Some(93.0), 604800),
        ],
        None,
    );
    for (glyphs, rich) in [
        (GlyphSet::Unicode, "!! week ⣿⣿⣿⣀ 93% used · 5h 82% used"),
        (GlyphSet::Ascii, "!! week ###. 93% used - 5h 82% used"),
    ] {
        let layout = Layout::new(80, glyphs);
        let candidates = mini_candidates(&s, "model", None, NOW, layout);
        let separator = crate::theme::glyphs::Glyphs::of(glyphs).separator;
        assert_eq!(
            text(std::slice::from_ref(&candidates[0].line)),
            format!("{rich} {separator} /usage")
        );
        let lines: Vec<_> = candidates
            .iter()
            .map(|candidate| text(std::slice::from_ref(&candidate.line)))
            .collect();
        let one = "!! week 93% used";
        let hinted = format!("{one} {separator} /usage");
        assert_eq!(lines.iter().filter(|line| *line == one).count(), 1);
        let at = lines.iter().position(|line| line == one);
        assert_eq!(
            at.and_then(|at| at.checked_sub(1)).map(|at| &lines[at]),
            Some(&hinted),
            "{lines:?}"
        );
    }
}

#[test]
fn limit_refusal_retains_the_turn_endpoint_after_selection_changes() {
    use wisp_protocol::{
        AgentEvent, ErrorDetail, ErrorKind, FailurePhase, FailureSource, RetryClass, RetryFocus,
        RetryOffer,
    };
    const HOUR: i64 = 3600;
    let time = |at| {
        if at == NOW + HOUR {
            "Fri 30 Oct 09:00 +00:00".into()
        } else {
            "Sun 1 Nov 15:10 +00:00".into()
        }
    };
    let guard = UsageWindow {
        key: wisp_protocol::plan_usage::RETRY_AFTER_KEY.into(),
        label: "Retry after".into(),
        scope: UsageScope::Model("claude-fable-5-2".into()),
        resets_at: Some(NOW + HOUR),
        ..window("Retry after", None, 604800)
    };
    let reading = UsageWindow {
        scope: UsageScope::ModelFamily("Fable".into()),
        ..window("Fable weekly", Some(100.0), 604800)
    };
    for (account, guarded, armed, status) in [
        (Some("example"), true, true, 429),
        (None, true, false, 429),
        (Some("example"), false, true, 429),
        (Some("example"), true, true, 503),
    ] {
        let mut transcript = crate::transcript::Transcript::new(crate::transcript::Config {
            provider: "Anthropic".into(),
            cache_ttl: wisp_protocol::CacheTtl::OneHour,
            logging: true,
        })
        .with_reset_time(time);
        transcript.endpoint(account);
        transcript.apply(&AgentEvent::turn_started(1), std::time::Duration::ZERO);
        transcript.endpoint(Some("example2"));
        let mut detail = ErrorDetail::new(
            FailurePhase::Response,
            FailureSource::Endpoint,
            RetryClass::Never,
        );
        detail.status = Some(status);
        detail.limit_reached = Some(Box::new(if guarded {
            guard.clone()
        } else {
            window("Weekly", None, 604800)
        }));
        detail.model_limit = Some(Box::new(reading.clone()));
        transcript.apply(
            &turn_ended(End {
                ending: Ending::Error(ErrorKind::RateLimit),
                message: "example refusal".into(),
                detail: Some(detail),
                attempts: 1,
                offer: Some(RetryOffer {
                    retry: true,
                    switch: true,
                    focus: RetryFocus::Retry,
                    suggest: None,
                    retries_at: armed.then_some(NOW + HOUR + 60),
                }),
                ..End::default()
            }),
            std::time::Duration::ZERO,
        );
        for columns in [40, 80, 120] {
            for glyphs in [GlyphSet::Unicode, GlyphSet::Ascii] {
                let renderer = crate::markdown::Renderer::new(Layout::new(columns, glyphs));
                let draw = |transcript: &mut crate::transcript::Transcript| {
                    text(&transcript.rows(&renderer, crate::transcript::Detail::Full))
                };
                let shown = draw(&mut transcript);
                let is_guard = guarded && status == 429;
                let sep = if glyphs == GlyphSet::Unicode {
                    "·"
                } else {
                    "-"
                };
                let expected = if is_guard && account.is_none() {
                    "Request rate limited"
                } else if is_guard {
                    "example is rate limited"
                } else {
                    "example reached its usage limit"
                };
                assert!(shown.contains(expected), "{shown}");
                assert_eq!(
                    shown.contains("Wisp retries by itself then."),
                    is_guard && armed,
                    "{shown}"
                );
                assert!(!shown.contains("example2"), "{shown}");
                if is_guard && account.is_some() {
                    let (headline, reading, kept) = if columns == 40 {
                        (
                            format!("{expected} {sep} retry\n   after Fri 30 Oct 09:00 +00:00"),
                            format!(
                                "Fable weekly 100% used {sep} resets Sun\n   1 Nov 15:10 +00:00"
                            ),
                            "Wisp didn't add this turn to the\n   chat's history.",
                        )
                    } else {
                        (
                            format!("{expected} {sep} retry after Fri 30 Oct 09:00 +00:00"),
                            format!("Fable weekly 100% used {sep} resets Sun 1 Nov 15:10 +00:00"),
                            "Wisp didn't add this turn to the chat's history.",
                        )
                    };
                    assert!(
                        shown.contains(&format!("{headline}\n   {reading}\n   {kept}")),
                        "{shown}"
                    );
                }
                transcript.apply(
                    &AgentEvent::PlanUsageChanged {
                        request: None,
                        endpoint: "example".into(),
                        state: state(vec![window("Fable weekly", Some(1.0), 604800)], None),
                    },
                    std::time::Duration::ZERO,
                );
                assert_eq!(shown, draw(&mut transcript));
            }
        }
    }
}

#[test]
fn the_model_reads_the_percent_and_the_words_usage_and_account_show() {
    use crate::chrome::account::{self, Surface};
    use wisp_tool_text::usage as words;

    for (value, shown) in [
        (0.0, "0%"),
        (0.4, "0.4%"),
        (43.0, "43%"),
        (12.5, "12.5%"),
        (99.4, "99.4%"),
        (99.6, "99.6%"),
        (99.9, "99.9%"),
        (100.0, "100%"),
    ] {
        assert_eq!(percent(Percent::try_from(value).unwrap()), shown, "{value}");
        assert_eq!(wisp_tool_text::config::percent(value), shown, "{value}");
    }
    assert_eq!(UNKNOWN_USAGE, wisp_tool_text::config::UNKNOWN_USAGE);
    assert_eq!(crate::transcript::copy::SEP, wisp_tool_text::SEP);
    assert_eq!(
        crate::chrome::account::billing_word(crate::chrome::account::AccountState::Expired),
        wisp_tool_text::config::SIGN_IN_EXPIRED
    );
    assert_eq!(
        crate::chrome::accounts::USAGE_UNAVAILABLE,
        words::USAGE_UNAVAILABLE
    );
    assert_eq!(account::THIS_CHAT, words::THIS_CHAT);
    assert_eq!(copy::NOT_PRICED, words::NOT_PRICED);
    assert_eq!(
        account::login_again(Surface::App, "second", false),
        words::login_again("second")
    );
    assert_eq!(
        crate::chrome::context::WARNING_FROM_PERCENT,
        words::WARNING_FROM_PERCENT
    );
    assert_eq!(OVER_FROM_PERCENT, words::OVER_FROM_PERCENT);
    for at in [None, Some(NOW - 1), Some(NOW), Some(NOW + 1)] {
        let mut row = window("5-hour", Some(42.0), 18_000);
        row.resets_at = at;
        assert_eq!(row.reset_passed(NOW), words::reset_since(at, NOW));
    }
}
