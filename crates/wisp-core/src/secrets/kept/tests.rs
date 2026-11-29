use wisp_protocol::log::{LogEvent, LogRecord};

use super::*;
use crate::session::{REDACTED, held};

fn spans(texts: &[&str], starts: &str, ends: &str, length: Option<usize>) -> Vec<String> {
    find_spans(texts, starts, ends, length)
}

#[test]
fn find_spans_refuses_ambiguity_and_takes_the_recorded_length() {
    let one = ["token=CANARY-abcdef-0001 and more"];
    assert_eq!(spans(&one, "CANA", "0001", None), ["CANARY-abcdef-0001"]);
    assert!(spans(&one, "", "0001", None).is_empty());
    assert!(spans(&one, "CANA", "", None).is_empty());
    assert!(spans(&["CANA0001"], "CANA", "0001", None).is_empty());
    assert_eq!(spans(&["CANAx0001"], "CANA", "0001", None), ["CANAx0001"]);
    assert_eq!(spans(&["CANA\u{e9}0001"], "CANA", "0001", None).len(), 1);
    for broken in [
        "CANA bcd 0001",
        "CANA\nbcd\n0001",
        "CANA\"bcd\"0001",
        "CANA'bcd'0001",
        "CANA`bcd`0001",
    ] {
        assert!(
            spans(&[broken], "CANA", "0001", None).is_empty(),
            "{broken}"
        );
    }
    assert_eq!(
        spans(&["\"CANA-quoted-0001\""], "CANA", "0001", None),
        ["CANA-quoted-0001"]
    );
    let two = ["CANA-one-0001 CANA-two-0001"];
    assert_eq!(
        spans(&two, "CANA", "0001", None),
        ["CANA-one-0001", "CANA-two-0001"]
    );
    assert_eq!(spans(&two, "CANA", "0001", Some(13)).len(), 2);
    assert!(spans(&two, "CANA", "0001", Some(14)).is_empty());
    let repeated = ["CANA-0001-CANA-0001"];
    assert_eq!(spans(&repeated, "CANA", "0001", None).len(), 2);
    assert_eq!(
        spans(&repeated, "CANA", "0001", Some(19)),
        ["CANA-0001-CANA-0001"]
    );
    assert_eq!(spans(&repeated, "CANA", "0001", Some(9)), ["CANA-0001"]);
    let twice = ["id=CANA-same-0001", "again CANA-same-0001"];
    assert_eq!(spans(&twice, "CANA", "0001", None), ["CANA-same-0001"]);
    let overlapping = ["CANACANA-0001"];
    assert_eq!(
        spans(&overlapping, "CANA", "0001", None),
        ["CANA-0001", "CANACANA-0001"]
    );
}

fn text_line(index: usize, text: &str) -> Line {
    Line::Record(Box::new(LogRecord {
        schema_version: 29,
        seq: index as u64,
        at: "2026-10-23T12:00:00Z".to_owned(),
        event: LogEvent::ImageLost {
            turn: 1,
            sha256: "ab".repeat(32),
            note: text.to_owned(),
        },
    }))
}

fn seen_line(index: usize, length: u64, starts: &str, ends: &str) -> Line {
    Line::Record(Box::new(LogRecord {
        schema_version: 29,
        seq: index as u64,
        at: "2026-10-23T12:00:00Z".to_owned(),
        event: LogEvent::SecretSeen {
            name: "LEAKED_TOKEN".to_owned(),
            length,
            starts_with: starts.to_owned(),
            ends_with: ends.to_owned(),
        },
    }))
}

fn hides(value: &str) -> bool {
    held().mask(value) == REDACTED
}

#[test]
fn rehold_holds_one_span_and_skips_records_without_both_ends() {
    let empty_end = "CANARY-empty-end-value-0001";
    rehold(&[
        text_line(0, &format!("sent {empty_end}")),
        seen_line(1, 27, "CANA", ""),
        seen_line(2, 27, "", "0001"),
    ]);
    assert!(!hides(empty_end));
    let (first, second) = ("CANARY-twin-aaaa-value-0002", "CANARY-twin-bbbb-value-0002");
    rehold(&[
        text_line(0, &format!("sent {first}")),
        text_line(1, &format!("and {second}")),
        seen_line(2, 27, "CANA", "0002"),
    ]);
    assert!(!hides(first) && !hides(second));
    let single = "CANARY-only-one-value-0003";
    rehold(&[
        text_line(0, "nothing here"),
        text_line(1, &format!("sent {single} once")),
        Line::Damaged(wisp_protocol::log::DamageKind::Unreadable),
        seen_line(3, 26, "CANA", "0003"),
    ]);
    assert!(hides(single));
    let late = "CANARY-late-value-0004-xyz";
    rehold(&[
        seen_line(0, 26, "CANA", "-xyz"),
        text_line(1, &format!("sent {late}")),
    ]);
    assert!(!hides(late));
    let wrong_length = "CANARY-wrong-length-0005";
    rehold(&[
        text_line(0, &format!("sent {wrong_length}")),
        seen_line(1, 99, "CANA", "0005"),
    ]);
    assert!(!hides(wrong_length));
}
