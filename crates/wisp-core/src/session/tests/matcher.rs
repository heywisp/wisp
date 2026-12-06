use wisp_protocol::{OutputKind, ToolAction, ToolDisplay, ToolPurpose, ToolView};

use super::*;
use crate::tool::{scrub_held_text, scrub_tool_call};

const KINDS: [RedactionKind; 3] = [
    RedactionKind::LogOnly,
    RedactionKind::Held,
    RedactionKind::Masked,
];
const VALUES: [&str; 9] = [
    "CANARY",
    "CANARY-long-password-for-test",
    "NARY-tail-CANARY",
    "CANARY-overlap",
    "fixture CANARY joined",
    "CANARY-stripped-spelling",
    "CANARY\u{7f}debug-only",
    "CANARY-\"debug\"-\\-\u{1f642}",
    REDACTED,
];

fn escaped(level: usize) -> String {
    format!(
        "{}u0043ANARY-long-password-for-test",
        "\\".repeat(1 << (level - 1))
    )
}

fn base64_aligned(leading: usize) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!(
        "{}{}/end",
        "x".repeat(leading),
        VALUES[1]
    ))
}

fn scrub_call(
    list: &Redactions,
    text: &str,
    refused: bool,
) -> (String, serde_json::Value, ToolDisplay) {
    let mut name = "write".to_owned();
    let mut input = json!({ "path": "example.rs", "content": [text, { "nested": text }] });
    let mut display = ToolDisplay {
        action: ToolAction::Write,
        verbs: None,
        target: "example.rs".to_owned(),
        output: OutputKind::Text,
        view: Some(ToolView::Code {
            language: None,
            code: text.to_owned(),
        }),
        title: None,
        purpose: ToolPurpose::Run,
    };
    scrub_tool_call(&mut name, &mut input, &mut display, None, list, refused);
    (name, input, display)
}

#[test]
fn matcher_fixed_spellings_and_overlaps() {
    let list = Redactions::typed([
        VALUES[0].to_owned(),
        VALUES[1].to_owned(),
        "NARY-overlap-CANARY".to_owned(),
        "CANARY gap CANARY!".to_owned(),
    ]);
    for list in [&list, &list.compiling()] {
        for (text, expected) in [
            (VALUES[1], REDACTED),
            ("CANARY-overlap-CANARY!", "[redacted]!"),
            ("CANARY gap CANARY!", REDACTED),
        ] {
            assert_eq!(list.mask(text), expected);
        }
        for leading in 0..3 {
            let text = base64_aligned(leading);
            assert!(list.has_secret_check_match(&text));
            assert!(list.mask(&text).contains(REDACTED));
        }
        for level in 1..=4 {
            let spelling = escaped(level);
            let text = format!("!!{spelling}.");
            let entries = list.search_entries(RedactionKind::Masked);
            let (runs, boundary, _) = matched(&entries, text.as_bytes(), 0, false, 0);
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0], 2..2 + spelling.len());
            assert_eq!(boundary, text.len());
            assert_eq!(list.mask(&text), format!("!!{REDACTED}."));
        }
    }

    let repeated =
        Redactions::held_only(["act", "CANARY[redacted]", "x[redacted]"].map(str::to_owned));
    for list in [&repeated, &repeated.compiling()] {
        for (text, expected) in [
            (
                "left [redacted] act right",
                "left [redacted] [redacted] right",
            ),
            (
                r"left [redacted] \u0061ct right",
                "left [redacted] [redacted] right",
            ),
            (
                "left CANARY[redacted] right",
                "left [redacted][redacted] right",
            ),
            ("left xx[redacted] right", REDACTED),
        ] {
            let once = list.scrub_repeat(text);
            assert_eq!(once, expected, "{text}");
            assert_eq!(list.scrub_repeat(&once), once, "{text}");
        }
        let text = "left [redacted] act right";
        let once = scrub_held_text(text, list);
        assert_eq!(once, "left [redacted] [redacted] right");
        assert_eq!(scrub_held_text(&once, list), once);
    }

    let short = Redactions::held_only([VALUES[0].to_owned()]);
    let log = Redactions::log_only([VALUES[0].to_owned()]);
    let upgraded = log.union([&short, &Redactions::typed([VALUES[0].to_owned()])]);
    for list in [&short, &short.compiling()] {
        for (text, hits) in [
            ("!CANARY!", true),
            ("aCANARY!", false),
            ("!CANARY_", false),
            ("aCANARY1", false),
        ] {
            assert_eq!(list.has_secret_check_match(text), hits);
            assert!(!list.has_match(text, RedactionKind::Masked));
        }
    }
    for list in [&upgraded, &upgraded.compiling()] {
        assert_eq!(list.0.len(), 1);
        assert!(list.has_secret_check_match("aCANARY1"));
        assert_eq!(list.mask("!CANARY!"), format!("!{REDACTED}!"));
    }

    let spellings = Redactions::held_only(VALUES[4..].iter().map(|text| (*text).to_owned()));
    for list in [&spellings, &spellings.compiling()] {
        for text in ["fixture\nCANARY joined", "CANARY-\u{200b}stripped-spelling"] {
            assert!(!list.has_secret_check_match(text));
            assert_eq!(scrub_held_text(text, list), REDACTED);
        }
        let debug = format!("{:?}", VALUES[6]);
        let json = serde_json::to_string(VALUES[6]).unwrap();
        assert_ne!(debug, json);
        assert!(
            list.0
                .iter()
                .any(|entry| entry.value == debug[1..debug.len() - 1])
        );
        assert_eq!(list.scrub(&debug), format!("\"{REDACTED}\""));
        assert_eq!(scrub_held_text("before [redacted] after", list), REDACTED);
    }

    let dense = Redactions::typed(["aaaa".to_owned(), VALUES[0].to_owned()]);
    let text = "a".repeat(65_536);
    for list in [&dense, &dense.compiling()] {
        assert_eq!(list.mask(&text), REDACTED);
    }
}

#[test]
fn isolated_values_follow_their_redaction_kind() {
    let log_only = "saffron-CANARY-record";
    let held_short = "cobaltCANARY";
    let held_long = "juniper-CANARY-long-value";
    let masked = "bronzeCANARY";
    let list = Redactions::log_only([log_only.to_owned()]).union([
        &Redactions::held_only([held_short.to_owned(), held_long.to_owned()]),
        &Redactions::typed([masked.to_owned()]),
    ]);
    let compiled = list.compiling();
    for (text, expected, secret) in [
        (log_only, [true, false, false], false),
        (held_short, [true, true, false], true),
        (held_long, [true, true, false], true),
        (masked, [true, true, true], true),
        ("precobaltCANARYpost", [true, true, false], false),
        (
            "prejuniper-CANARY-long-valuepost",
            [true, true, false],
            true,
        ),
        ("prebronzeCANARYpost", [true, true, true], true),
        ("olive-CANARY-unregistered", [false, false, false], false),
    ] {
        for (path, list) in [("loop", &list), ("compiled", &compiled)] {
            assert_eq!(
                KINDS.map(|kind| list.has_match(text, kind)),
                expected,
                "{path}: {text}"
            );
            assert_eq!(list.has_secret_check_match(text), secret, "{path}: {text}");
        }
    }
}

fn next(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as usize
}

fn sample(seed: &mut u64) -> (Redactions, String, [usize; 3]) {
    let mut list = Redactions::typed([VALUES[0].to_owned()]);
    for &value in &VALUES {
        let one = [value.to_owned()];
        list = list.union([&match next(seed) % 4 {
            0 => Redactions::log_only(one),
            1 => Redactions::held_only(one),
            2 => Redactions::typed(one),
            _ => continue,
        }]);
    }
    let mut text = VALUES[0].repeat(384);
    let first = text.len() - 2;
    text.push_str(" !! ");
    let second = text.len() + 2;
    text.push_str(&escaped(1 + next(seed) % 4));
    let third = text.len();
    for _ in 0..10 {
        text.push_str(["_", "!", "\n", "", "_\t… "][next(seed) % 5]);
        text.push_str(&match next(seed) % 8 {
            0 => base64_aligned(next(seed) % 3),
            1 => escaped(1 + next(seed) % 4),
            2 => "fixture\nCANARY joined".to_owned(),
            3 => "CANARY-\u{feff}stripped-spelling".to_owned(),
            4 => format!("{:?}", VALUES[6]),
            5 => "CANARY-long…".to_owned(),
            _ => VALUES[next(seed) % VALUES.len()].to_owned(),
        });
    }
    (list, text, [first, second, third])
}

fn compare_seeds(count: u64) {
    for case in 1..=count {
        let (reference, text, [first, second, third]) = sample(&mut (case * 0xa881_31a5));
        let compiled = reference.compiling();
        for text in [
            &text[..],
            &text[third..],
            &text[first - 2..third],
            "ordinary filler",
        ] {
            let checks = |list: &Redactions| {
                (
                    KINDS.map(|kind| list.has_match(text, kind)),
                    list.has_secret_check_match(text),
                    list.has_cut_match(text),
                    list.scrub(text),
                    list.mask(text),
                    list.mask_bytes(text.as_bytes()),
                    scrub_held_text(text, list),
                    [false, true].map(|refused| scrub_call(list, text, refused)),
                )
            };
            assert!(
                checks(&reference) == checks(&compiled),
                "text parity, seed {case}"
            );
        }
        let (mut a, mut b) = (MaskTail::default(), MaskTail::default());
        let bytes = text.as_bytes();
        for [from, to] in [0, first, second, third, bytes.len()]
            .array_windows()
            .copied()
        {
            assert_eq!(
                reference.mask_chunk(&bytes[from..to], &mut a),
                compiled.mask_chunk(&bytes[from..to], &mut b),
                "seed {case}, bytes {from}..{to}"
            );
            assert_eq!((&a.bytes, a.covered), (&b.bytes, b.covered), "seed {case}");
            if from == 0 {
                assert!(a.covered > 0, "seed {case} did not exercise covered carry");
            }
        }
        assert_eq!(
            reference.release(&mut a),
            compiled.release(&mut b),
            "seed {case}"
        );
        assert_eq!(
            (a.bytes, a.covered),
            (b.bytes, b.covered),
            "seed {case}, after release"
        );
    }
}

#[test]
fn compiled_matcher_matches_loop() {
    compare_seeds(24);
}

#[test]
#[ignore]
fn compiled_matcher_matches_loop_soak() {
    compare_seeds(1024);
}

#[test]
fn registry_compiles_once_per_class_and_version() {
    let typed = Redactions::new(["CANARY-matcher-registry-long".to_owned()]);
    let short = Redactions::held_only(["CANARYshort".to_owned()]);
    let incoming = typed.union([&short]);
    let first_twin = incoming.compiling();
    let second_twin = incoming.compiling();
    assert!(!Arc::ptr_eq(
        first_twin.1.as_ref().unwrap(),
        second_twin.1.as_ref().unwrap()
    ));
    register(&incoming);
    let old = held();
    let cache = old.1.as_ref().unwrap();
    assert!(cache.iter().all(|entry| entry.get().is_none()));
    let reader = held();
    assert!(Arc::ptr_eq(cache, reader.1.as_ref().unwrap()));
    for class in [
        Class::LogOnly,
        Class::Held,
        Class::Masked,
        Class::Long,
        Class::Short,
    ] {
        let first = old.compiled(class).unwrap().automaton.as_ref().unwrap();
        let second = reader.compiled(class).unwrap().automaton.as_ref().unwrap();
        assert!(std::ptr::eq(first, second));
    }
    register(&incoming);
    assert!(Arc::ptr_eq(cache, held().1.as_ref().unwrap()));
    register_secrets(["CANARY-matcher-registry-new".to_owned()]);
    let fresh = held();
    let next = fresh.1.as_ref().unwrap();
    assert!(!Arc::ptr_eq(cache, next));
    assert!(next.iter().all(|entry| entry.get().is_none()));
    for list in [typed.clone(), incoming, fresh.union([&typed])] {
        assert!(list.1.is_none());
        assert!(matches!(
            list.search_entries(RedactionKind::LogOnly),
            Entries::Loop(_)
        ));
    }
}
