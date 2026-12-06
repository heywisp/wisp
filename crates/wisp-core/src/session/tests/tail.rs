use super::super::read_counts::ReadCount;
use super::*;
use crate::test_guard::{ended_event, pick, protocol_fixture};
use std::sync::LazyLock;
use wisp_protocol::log::{FeatureState, LoggedInput};
use wisp_protocol::{DeliveryMode, InputId, QuestionEnd};

const ID: &str = "aa";
const MIB: usize = 1024 * 1024;

fn log(dir: &Path) -> SessionLog {
    let store = JsonlStore::open(dir).unwrap();
    let mut log = SessionLog::new(Box::new(store), ID);
    add(&mut log, started());
    log
}

fn add(log: &mut SessionLog, event: LogEvent) -> u64 {
    let seq = log.next_seq();
    assert_eq!(log.record(event), None);
    seq
}

fn find(log: &SessionLog, pairs: &[(&str, &str)]) -> Option<Tail> {
    log.tail(
        log.next_seq(),
        &TailNow {
            pairs,
            ..TailNow::default()
        },
    )
}

fn fixture(name: &str) -> LogEvent {
    protocol_fixture(name).event
}

fn reopened(dir: &Path) -> (JsonlStore, Reopened) {
    let mut store = JsonlStore::open(dir).unwrap();
    let opened = store.reopen(ID, ResumeLock::Required).unwrap();
    (store, opened)
}

fn opening(log: &mut SessionLog, turn: u64, size: usize) -> u64 {
    static TEMPLATE: LazyLock<LogEvent> = LazyLock::new(|| fixture("log_turn_started"));
    let mut event = TEMPLATE.clone();
    let LogEvent::TurnStarted { turn: no, text, .. } = &mut event else {
        unreachable!()
    };
    *no = turn;
    *text = "x".repeat(size);
    add(log, event)
}

fn end(log: &mut SessionLog, turn: u64, broken: bool, waiting: Option<&InputId>) {
    end_with(log, turn, broken, waiting.into_iter());
}

fn end_with<'a>(
    log: &mut SessionLog,
    turn: u64,
    broken: bool,
    waiting: impl Iterator<Item = &'a InputId>,
) {
    static NORMAL: LazyLock<LogEvent> = LazyLock::new(|| fixture("log_turn_ended"));
    static FAILED: LazyLock<LogEvent> = LazyLock::new(|| fixture("log_turn_ended_error"));
    let mut event = if broken { &*FAILED } else { &*NORMAL }.clone();
    let LogEvent::TurnEnded { turn: no, .. } = &mut event else {
        unreachable!()
    };
    *no = turn;
    add(log, event);
    log.close_end(waiting);
}

fn accept(log: &mut SessionLog, id: &InputId) -> u64 {
    accept_with(log, id, false)
}

fn accept_with(log: &mut SessionLog, id: &InputId, letter: bool) -> u64 {
    static TEMPLATE: LazyLock<LogEvent> = LazyLock::new(|| fixture("log_input_accepted"));
    let mut event = TEMPLATE.clone();
    let LogEvent::InputAccepted {
        turn,
        id: accepted,
        mode,
        text,
        images,
        from,
        ..
    } = &mut event
    else {
        unreachable!()
    };
    *turn = None;
    *accepted = id.clone();
    *mode = DeliveryMode::Queue;
    *text = "CANARY input".into();
    images.clear();
    if letter {
        let mail = fixture("log_input_accepted_mail");
        let LogEvent::InputAccepted { from: sender, .. } = mail else {
            unreachable!()
        };
        *from = sender;
    }
    add(log, event)
}

#[test]
fn ranged_read_cost_ignores_old_bytes_and_records() {
    let input = InputId("tui-0010".into());
    let run = |records, size| {
        let dir = tempfile::tempdir().unwrap();
        let mut log = log(dir.path());
        let waiting = accept(&mut log, &input);
        for _ in 0..records {
            add(
                &mut log,
                LogEvent::Rejected {
                    turn: None,
                    id: None,
                    kind: None,
                    reason: "x".repeat(size),
                },
            );
        }
        for turn in 1..=11 {
            opening(&mut log, turn, 4);
            end(&mut log, turn, false, Some(&input));
        }
        let tail = find(&log, &[]).unwrap();
        assert_eq!(tail.before, 1);
        assert!(tail.ranges.contains(&(waiting..waiting + 1)));
        let (all, full) =
            count_log_reads(|| log.store.reader(ID, log.next_seq()).unwrap()().unwrap());
        let expected = tail
            .ranges
            .iter()
            .flat_map(|range| {
                all[range.start as usize..range.end as usize]
                    .iter()
                    .cloned()
            })
            .collect::<Vec<_>>();
        let (cut, read) =
            count_log_reads(|| log.store.ranges(ID, &tail.ranges).unwrap()().unwrap());
        assert_eq!(cut, expected);
        assert_eq!(read.lines, cut.len());
        let bytes: u64 = tail
            .ranges
            .iter()
            .map(|range| log.store.bytes(ID, range.clone()).unwrap() + u64::from(range.start != 0))
            .sum();
        assert_eq!(read.bytes as u64, bytes);
        (full, read)
    };
    let (short_bytes, base) = run(100, 256);
    let (long_bytes, same) = run(100, 4 * 256);
    assert!(long_bytes.bytes > short_bytes.bytes);
    assert_eq!(long_bytes.lines, short_bytes.lines);
    assert_eq!(same, base);
    let (few, base) = run(100, 0);
    let (many, same) = run(400, 0);
    assert!(many.lines > few.lines);
    assert_eq!(same, base);
}

#[test]
fn exact_ranges_require_byte_and_line_proof() {
    use std::slice::from_ref;

    for case in [
        "short",
        "unlink",
        "replace",
        "lines",
        "lookup-separator",
        "suffix-separator",
        "damage",
        "append-error",
        "truncate-error",
        "append",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = JsonlStore::open(dir.path()).unwrap();
        let path = store.path(ID);
        let template = ended_event(0);
        let r = |seq| record(seq, template.clone());
        for seq in 0..3 {
            store.append(ID, &r(seq)).unwrap();
        }
        let range = 1..3;
        let ranges = match case {
            "lookup-separator" => vec![1..2, 2..3],
            "suffix-separator" => vec![0..1, 2..3],
            _ => vec![range.clone()],
        };
        let read = store.ranges(ID, &ranges).unwrap();
        let bytes = fs::read(&path).unwrap();
        match case {
            "short" => OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(bytes.len() as u64 - 1)
                .unwrap(),
            "unlink" => fs::remove_file(&path).unwrap(),
            "replace" => {
                fs::rename(&path, dir.path().join("aside")).unwrap();
                fs::write(&path, &bytes).unwrap();
            }
            "lines" => {
                let first = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
                let mut shorter = bytes[..first * 2 - 1].to_vec();
                shorter.resize(bytes.len() - 1, b' ');
                shorter.push(b'\n');
                fs::write(&path, shorter).unwrap();
            }
            "lookup-separator" | "suffix-separator" => {
                let mut changed = bytes;
                let n = usize::from(case == "suffix-separator");
                let (before, _) = changed
                    .iter()
                    .enumerate()
                    .filter(|&(_, &b)| b == b'\n')
                    .nth(n)
                    .unwrap();
                changed[before] = b' ';
                fs::write(&path, changed).unwrap();
            }
            "damage" | "truncate-error" => {
                drop(read);
                drop(store);
                let mut damaged = bytes.clone();
                if case == "damage" {
                    damaged[0] = b'!';
                } else {
                    damaged.extend(b"CANARY torn");
                }
                fs::write(&path, damaged).unwrap();
                let (mut store, reopened) = reopened(dir.path());
                if case == "damage" {
                    assert!(matches!(reopened.lines[0], Line::Damaged(_)));
                } else {
                    assert!(reopened.truncated_bytes > 0);
                    assert!(store.ranges(ID, from_ref(&range)).is_some());
                    fail_append(&mut store, &path, &r(3));
                }
                assert!(store.ranges(ID, from_ref(&range)).is_none(), "{case}");
                continue;
            }
            "append-error" => {
                fail_append(&mut store, &path, &r(3));
                assert!(store.ranges(ID, from_ref(&range)).is_none());
                continue;
            }
            "append" => {
                store.append(ID, &r(3)).unwrap();
                assert_eq!(read().unwrap(), [r(1), r(2)]);
                continue;
            }
            _ => unreachable!(),
        }
        assert!(read().is_err(), "{case}");
    }
}

fn fail_append(store: &mut JsonlStore, path: &Path, record: &LogRecord) {
    store.open.as_mut().unwrap().log.file = File::open(path).unwrap();
    assert!(store.append(ID, record).is_err());
}

fn compact(log: &mut SessionLog, turn: Option<u64>) {
    let mut event = fixture("log_context_compacted_native");
    let LogEvent::ContextCompacted { turn: at, .. } = &mut event else {
        unreachable!()
    };
    *at = turn;
    add(log, event);
}

#[derive(Default)]
struct Rule {
    n: u64,
    size: usize,
    last_size: usize,
    compacted: &'static [u64],
    manual: u64,
    failed: u64,
    first_failed: Option<u64>,
    question: u64,
    rewind: u64,
    after_new: Option<u64>,
}

#[test]
fn tail_selects_the_stated_first_shown_turn() {
    rule_case("plain", 100, Some(91), |_| {});
    rule_case("exactly ten", 10, None, |_| {});
    rule_case("1 MiB", 100, Some(93), |r| r.size = MIB - 4096);
    rule_case("giant last", 100, Some(100), |r| r.last_size = 12 * MIB);
    rule_case("five large", 5, Some(4), |r| r.size = 4 * MIB - 4096);
    rule_case("compacted", 100, Some(94), |r| r.compacted = &[94]);
    rule_case("running compaction", 100, Some(100), |r| {
        r.compacted = &[101]
    });
    rule_case("failed", 100, Some(92), |r| r.failed = 90);
    rule_case("question", 100, Some(92), |r| r.question = 90);
    for (point, compacted, first, next) in [
        (99, &[94, 99][..], Some(94), Some(94)),
        (99, &[][..], Some(89), Some(90)),
        (92, &[][..], Some(82), Some(83)),
        (85, &[][..], Some(75), Some(76)),
    ] {
        rule_case(
            &format!("rewind {point} with {compacted:?}"),
            100,
            first,
            |r| {
                r.rewind = point;
                r.compacted = compacted;
                r.after_new = next;
            },
        );
    }
    for compacted in [&[][..], &[99][..]] {
        rule_case("manual before rewind", 99, Some(98), |r| {
            r.manual = 98;
            r.rewind = 99;
            r.compacted = compacted;
        });
    }
}

fn rule_case(name: &str, n: u64, expected: Option<u64>, tweak: impl FnOnce(&mut Rule)) {
    let mut rule = Rule {
        n,
        ..Rule::default()
    };
    tweak(&mut rule);
    let dir = tempfile::tempdir().unwrap();
    let (mut log, cut) = rule_log(&rule, dir.path());
    let now = TailNow::default();
    let first = |log: &SessionLog, cut| log.tail(cut, &now).map(|tail| tail.before + 1);
    assert_eq!(first(&log, cut), expected, "{name}");
    if let Some(expected) = rule.after_new {
        opening(&mut log, rule.n + 1, 4);
        end(&mut log, rule.n + 1, false, None);
        assert_eq!(
            first(&log, log.next_seq()),
            Some(expected),
            "{name} after one turn"
        );
    }
}

fn rule_log(rule: &Rule, dir: &Path) -> (SessionLog, u64) {
    let mut log = log(dir);
    let mut rewind_to = None;
    for turn in 1..=rule.n {
        let size = if turn == rule.n {
            rule.size.max(rule.last_size)
        } else if rule.n - turn < 10 {
            rule.size
        } else {
            1
        };
        let start = opening(&mut log, turn, size);
        if turn == rule.rewind {
            rewind_to = Some(start - 1);
        }
        if rule.compacted.contains(&turn) {
            compact(&mut log, Some(turn));
        }
        if rule.question == turn {
            add(
                &mut log,
                LogEvent::QuestionAsked {
                    turn,
                    call_id: "CANARY-question".into(),
                    questions: vec![],
                },
            );
        }
        if rule.question != 0 && turn == rule.question + 1 {
            add(
                &mut log,
                LogEvent::QuestionClosed {
                    turn: rule.question,
                    call_id: "CANARY-question".into(),
                    how: QuestionEnd::Stopped,
                },
            );
        }
        let failed = rule.first_failed.unwrap_or(rule.failed)..=rule.failed;
        end(&mut log, turn, failed.contains(&turn), None);
        if rule.manual == turn {
            compact(&mut log, None);
        }
    }
    let cut = log.next_seq();
    if rule.compacted.contains(&(rule.n + 1)) {
        opening(&mut log, rule.n + 1, 4);
        compact(&mut log, Some(rule.n + 1));
    }
    if let Some(to) = rewind_to {
        rewind_rule(&mut log, to, rule.rewind);
    }
    (log, cut)
}

fn rewind_rule(log: &mut SessionLog, to: u64, turn: u64) {
    add(
        log,
        LogEvent::Rewound {
            to,
            point: wisp_protocol::RewindPoint::Turn { turn },
            reason: wisp_protocol::RewindReason::User,
            messages: 0,
            blocks: 0,
            dropped: Default::default(),
            cache: wisp_protocol::CacheEffect::Kept,
        },
    );
}

#[test]
fn a_page_starts_at_the_stated_turn() {
    let cases = [
        (
            Rule {
                n: 30,
                compacted: &[22],
                ..Default::default()
            },
            30,
            20,
        ),
        (
            Rule {
                n: 9,
                ..Default::default()
            },
            9,
            0,
        ),
        (
            Rule {
                n: 30,
                first_failed: Some(18),
                failed: 29,
                ..Default::default()
            },
            30,
            17,
        ),
        (
            Rule {
                n: 30,
                last_size: 12 * MIB,
                ..Default::default()
            },
            30,
            29,
        ),
        (
            Rule {
                n: 30,
                rewind: 28,
                ..Default::default()
            },
            27,
            17,
        ),
    ];
    for (rule, cursor, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = rule_log(&rule, dir.path());
        let page = log.earlier(cursor).unwrap().unwrap().tail;
        assert_eq!(page.before, expected, "cursor {cursor}");
        let rows = log.store.ranges(ID, &page.ranges).unwrap()().unwrap();
        assert!(
            matches!(rows.last().unwrap().event, LogEvent::TurnEnded { turn, .. } if turn == cursor)
        );
        for absent in [40, rule.failed, rule.rewind] {
            assert_eq!(log.earlier(absent).unwrap(), None, "cursor {absent}");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut log = log(dir.path());
    let deliver = |log: &mut SessionLog, id, turn| {
        add(
            log,
            LogEvent::InputCommitted {
                turn,
                step: 1,
                inputs: vec![LoggedInput {
                    id,
                    text: "CANARY delivered".into(),
                    images: vec![],
                    note: None,
                    checklist_spans: vec![],
                }],
            },
        )
    };
    for n in 0..200 {
        let id = InputId(format!("mail-{n}"));
        accept_with(&mut log, &id, true);
        deliver(&mut log, id, 1);
    }
    let long = InputId("tui-long".into());
    let accepted = accept(&mut log, &long);
    let mut short = None;
    let mut to = 0;
    for turn in 1..=30 {
        let start = opening(&mut log, turn, 4);
        if turn == 26 {
            to = start - 1;
        }
        if let Some(id) = short.take() {
            deliver(&mut log, id, turn);
        }
        let id = InputId(format!("tui-{turn}"));
        accept(&mut log, &id);
        end_with(&mut log, turn, false, [&long, &id].into_iter());
        short = Some(id);
    }
    let read = |log: &SessionLog| {
        assert_eq!(log.marks.as_ref().unwrap().waits_for_test(accepted), 1);
        let (result, counts) = count_log_reads(|| log.earlier(24).unwrap().unwrap());
        assert_eq!(result.tail.before, 14);
        assert_eq!(counts.waiting, 14);
        assert_eq!(counts.letters, 200);
        assert_eq!(counts.lines, 0);
        assert_eq!(
            result
                .tail
                .ranges
                .iter()
                .filter(|range| **range == (accepted..accepted + 1))
                .count(),
            1
        );
        result
    };
    let live = read(&log);
    let reopen = |log: SessionLog, waiting: Option<&InputId>| {
        let rows = log.store.read(ID).unwrap();
        let next = log.next_seq();
        drop(log);
        let (store, _) = reopened(dir.path());
        let mut log = SessionLog::continuing(Box::new(store), ID, next);
        log.seed(&rows, std::iter::once(&long).chain(waiting));
        log
    };
    let mut log = reopen(log, short.as_ref());
    assert_eq!(read(&log), live);
    rewind_rule(&mut log, to, 26);
    assert_eq!(read(&log), live);
    assert_eq!(read(&reopen(log, short.as_ref())), live);
}

#[test]
fn tail_looks_up_only_current_and_next_features_and_keeps_the_logged_window_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = log(dir.path());
    let mut feature = |ep: &str, model: &str| {
        add(
            &mut log,
            LogEvent::DeferredTools {
                endpoint_name: Some(ep.into()),
                model: model.into(),
                state: FeatureState::FallenBack,
            },
        )
    };
    let old = feature("current", "one");
    let current = feature("current", "one");
    let next = feature("next", "two");
    let other = feature("current", "other");
    for id in ["tui-0007", "tui-00042", "tui-4", "tui-invalid"] {
        accept(&mut log, &InputId(id.into()));
    }
    for turn in 1..=11 {
        opening(&mut log, turn, 4);
        end(&mut log, turn, false, None);
    }
    let pairs = [("current", "one"), ("next", "two")];
    let tail = find(&log, &pairs).unwrap();
    assert_eq!(tail.window_id, Some(InputId("tui-00042".into())));
    for seq in [current, next] {
        assert!(tail.ranges.contains(&(seq..seq + 1)));
    }
    for seq in [old, other] {
        assert!(!tail.ranges.contains(&(seq..seq + 1)));
    }
    for i in 0..100 {
        accept(&mut log, &InputId(format!("client-{i}-90000")));
    }
    assert_eq!(find(&log, &pairs).unwrap().window_id, tail.window_id);
}

#[test]
fn recovery_dropping_plain_records_cannot_seed_marks() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = log(dir.path());
    let skipped = accept(&mut log, &InputId("tui-1".into()));
    let mut event = fixture("log_resume_fell_back");
    let LogEvent::ResumeFellBack {
        kept_through,
        dropped_through,
        covered_through,
        last_turn,
        damage,
        ..
    } = &mut event
    else {
        unreachable!()
    };
    *kept_through = Some(skipped - 1);
    *dropped_through = Some(skipped);
    *covered_through = None;
    *last_turn = None;
    damage.clear();
    add(&mut log, event);
    let next = log.next_seq();
    drop(log);
    let (store, reopened) = reopened(dir.path());
    assert!(
        reopened
            .lines
            .iter()
            .all(|line| matches!(line, Line::Record(_)))
    );
    let recovered = crate::resume::recover(reopened.lines, &store, &|_| None).unwrap();
    assert!(!recovered.records.iter().any(|rec| rec.seq == skipped));
    let mut log = SessionLog::continuing(Box::new(store), ID, next);
    log.seed(&recovered.records, std::iter::empty());
    assert!(log.marks.is_none());
}

#[test]
fn sparse_native_search_keeps_full_replay_model() {
    search_model_case(4, 4, true).unwrap();
}

#[test]
fn old_search_model_record_cost_is_bounded() {
    let small = search_model_case(4, 4, false).unwrap();
    assert!(small.bytes < MIB);
    for (model, reset) in [(12 * MIB, 4), (4, 12 * MIB), (5 * MIB, 5 * MIB)] {
        assert!(
            search_model_case(model, reset, false).is_none(),
            "{model}, {reset}"
        );
    }
}

fn search_model_case(model_bytes: usize, reset_bytes: usize, project: bool) -> Option<ReadCount> {
    use crate::resume::{latest_mail, transcript_with_latest};
    use wisp_protocol::{AgentEvent, Feature};

    let dir = tempfile::tempdir().unwrap();
    let mut log = log(dir.path());
    let with_model = |mut row: LogEvent, name: &str| {
        match &mut row {
            LogEvent::TurnStarted { model, text, .. } => {
                *model = Some(name.into());
                *text = "x".repeat(model_bytes);
            }
            LogEvent::SettingsChanged {
                model,
                endpoint_name,
                ..
            } => {
                *model = name.into();
                *endpoint_name = Some("direct".into());
            }
            _ => unreachable!(),
        }
        row
    };
    let source = add(
        &mut log,
        with_model(fixture("log_turn_started"), "CANARY-model-B"),
    );
    let refusal = add(&mut log, fixture("log_native_web_search"));
    let mut proven = fixture("log_native_web_search");
    let LogEvent::NativeWebSearch { state, .. } = &mut proven else {
        unreachable!()
    };
    *state = FeatureState::Proven;
    add(&mut log, proven);
    let switched = add(
        &mut log,
        with_model(fixture("log_settings_changed"), "CANARY-model-C"),
    );
    end(&mut log, 1, false, None);
    let mut turn = fixture("log_turn_started");
    let LogEvent::TurnStarted {
        turn: index,
        model,
        text,
        ..
    } = &mut turn
    else {
        unreachable!()
    };
    *index = 2;
    *model = None;
    *text = "x".repeat(reset_bytes);
    let reset = add(&mut log, turn);
    let mut search = fixture("log_native_web_search");
    let LogEvent::NativeWebSearch { endpoint_name, .. } = &mut search else {
        unreachable!()
    };
    *endpoint_name = "next".into();
    let fallback = add(&mut log, search);
    end(&mut log, 2, false, None);
    for turn in 3..=12 {
        opening(&mut log, turn, 4);
        end(&mut log, turn, false, None);
    }
    let pairs = [("direct", "CANARY-model-C"), ("next", "CANARY-model-C")];
    assert_eq!(find(&log, &[]).unwrap().before, 2);
    let tail = find(&log, &pairs)?;
    assert_eq!(tail.before, 2);
    let replay = |rows: &[LogRecord], first, tail| {
        transcript_with_latest(
            rows,
            &latest_mail(rows),
            &crate::tool::Toolbox::default(),
            None,
            None,
            first,
            tail,
        )
    };
    let features = |events: Vec<AgentEvent>| {
        pick!(events,
            AgentEvent::FeatureStateChanged { feature: Feature::NativeWebSearch, state: FeatureState::FallenBack, endpoint, model } => (endpoint, model))
    };
    let expected = features(replay(&log.store.read(ID).unwrap(), 0, None));
    assert_eq!(
        expected,
        [
            ("direct".to_owned(), "CANARY-model-B".to_owned()),
            ("next".to_owned(), "CANARY-model-C".to_owned())
        ]
    );
    for seq in [source, refusal, switched, reset, fallback] {
        assert!(tail.ranges.contains(&(seq..seq + 1)));
    }
    let (rows, count) = count_log_reads(|| log.store.ranges(ID, &tail.ranges).unwrap()().unwrap());
    let sparse = replay(&rows, tail.ranges.len() - 1, Some(&tail));
    assert_eq!(features(sparse.clone()), expected);
    if project {
        use wisp_protocol::link::ToClient;
        let read = |name: &str| {
            std::fs::read_to_string(crate::test_guard::protocol_fixtures().join(name)).unwrap()
        };
        let opening = serde_json::from_str(&read("opening.json")).unwrap();
        let mut snapshot: AgentEvent =
            serde_json::from_str(&read("event_session_snapshot.json")).unwrap();
        let AgentEvent::SessionSnapshot { view, now, .. } = &mut snapshot else {
            unreachable!()
        };
        view.events = sparse;
        let mut frames = [
            ToClient::Opened {
                opening,
                view: view.clone(),
                now: Some(now.clone()),
            },
            ToClient::event(snapshot),
        ];
        crate::session::register_secrets(["CANARY-model-B".into(), "CANARY-model-C".into()]);
        crate::agent::with_scrubbed_link_frames(&mut frames, None, None, |frames| {
            let json = serde_json::to_string(frames).unwrap();
            assert!(!json.contains("CANARY-model-") && json.contains("[redacted]"));
            assert_eq!(
                serde_json::from_str::<Vec<ToClient>>(&json).unwrap(),
                frames
            );
        })
        .unwrap();
    }
    Some(count)
}

#[test]
fn search_without_a_logged_model_source_requires_full_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::open(dir.path()).unwrap();
    let mut log = SessionLog::new(Box::new(store), ID);
    add(&mut log, fixture("log_native_web_search"));
    for turn in 1..=11 {
        opening(&mut log, turn, 4);
        end(&mut log, turn, false, None);
    }
    assert!(find(&log, &[("direct", "CANARY unknown")]).is_none());
    assert!(find(&log, &[("other", "CANARY unknown")]).is_some());
}

#[test]
fn logged_deliveries_include_implicit_openings_but_not_call_notes() {
    let mut committed = fixture("log_input_committed_noted");
    let LogEvent::InputCommitted { inputs, .. } = &mut committed else {
        unreachable!()
    };
    let mut note = inputs[0].clone();
    note.id = InputId("wisp-call-note-3-1".into());
    inputs.push(note);
    let rows = [
        fixture("log_turn_started"),
        fixture("log_input_delivered"),
        committed,
    ];
    let mut delivered = Vec::new();
    for row in &rows {
        crate::resume::visit_delivered_ids(row, |id| delivered.push(id.0.clone()));
    }
    assert_eq!(delivered, ["turn-1", "tui-3", "tui-4", "tui-4"]);
    let records: Vec<_> = (0..)
        .zip(rows)
        .map(|(seq, event)| record(seq, event))
        .collect();
    assert_eq!(crate::agent::view::input_ids(&records), ["tui-4"]);
}
