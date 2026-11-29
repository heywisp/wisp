use std::collections::{BTreeMap, BTreeSet};
use std::sync::{PoisonError, RwLock};

use wisp_plugin_api::kept_secrets::KeepRefusal;
use wisp_protocol::log::LogEvent;
use wisp_protocol::settings::holds_secret_word;
use wisp_protocol::{KEY_MAX, KeyProblem, Secret, check_secret, plain_variable};

use crate::session::{Line, json_strings};

#[cfg(test)]
mod tests;

static KEPT: RwLock<BTreeMap<String, Secret>> = RwLock::new(BTreeMap::new());

pub(crate) fn check_name(name: &str) -> Result<(), KeepRefusal> {
    if plain_variable(name) && holds_secret_word(name) {
        Ok(())
    } else {
        Err(KeepRefusal::BadName)
    }
}

pub(crate) fn checked(bytes: &[u8]) -> Result<&str, KeepRefusal> {
    let text = std::str::from_utf8(bytes).map_err(|_| KeepRefusal::NotText)?;
    check_secret(text).map_err(refusal)
}

fn refusal(problem: KeyProblem) -> KeepRefusal {
    match problem {
        KeyProblem::Empty => KeepRefusal::Empty,
        KeyProblem::TooLong => KeepRefusal::TooLong,
        KeyProblem::ManyLines => KeepRefusal::ManyLines,
        KeyProblem::NotPrintable | KeyProblem::Control => KeepRefusal::Control,
    }
}

pub(crate) fn keep(name: &str, value: &str) -> bool {
    crate::session::hold_entered(value);
    KEPT.write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), Secret::new(value));
    crate::session::maskable(value)
}

pub(crate) fn names() -> Vec<String> {
    let kept = KEPT.read().unwrap_or_else(PoisonError::into_inner);
    kept.keys().cloned().collect()
}

pub(crate) fn named(program: &str, args: &[String]) -> Vec<(String, String)> {
    let kept = KEPT.read().unwrap_or_else(PoisonError::into_inner);
    kept.iter()
        .filter(|(name, _)| {
            std::iter::once(program)
                .chain(args.iter().map(String::as_str))
                .any(|text| writes(text, name))
        })
        .map(|(name, value)| (name.clone(), value.expose().to_owned()))
        .collect()
}

fn continues_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn writes(text: &str, name: &str) -> bool {
    text.split('$').skip(1).any(|after| {
        let after = after.strip_prefix('{').unwrap_or(after);
        after
            .strip_prefix(name)
            .is_some_and(|rest| !rest.starts_with(continues_name))
    })
}

fn occurrences<'a>(run: &'a str, part: &'a str) -> impl Iterator<Item = usize> + 'a {
    run.char_indices()
        .map(|(at, _)| at)
        .filter(move |at| run[*at..].starts_with(part))
}

pub(crate) fn breaks_run(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`')
}

pub(crate) fn find_spans(
    texts: &[&str],
    starts: &str,
    ends: &str,
    length: Option<usize>,
) -> Vec<String> {
    let mut found = BTreeSet::new();
    if starts.is_empty() || ends.is_empty() {
        return Vec::new();
    }
    let longest = length.unwrap_or(KEY_MAX);
    for run in texts.iter().flat_map(|text| text.split(breaks_run)) {
        let closes: Vec<usize> = occurrences(run, ends).collect();
        for at in occurrences(run, starts) {
            let after = at + starts.len();
            let Some(gap) = run[after..].chars().next() else {
                continue;
            };
            let first = closes.partition_point(|close| *close < after + gap.len_utf8());
            for close in &closes[first..] {
                let span = &run[at..close + ends.len()];
                if span.len() > longest * 4 {
                    break;
                }
                let size = span.chars().count();
                if size <= longest && length.is_none_or(|length| size == length) {
                    found.insert(span.to_owned());
                }
            }
            if found.len() > 1 {
                return found.into_iter().collect();
            }
        }
    }
    found.into_iter().collect()
}

pub(crate) fn rehold(lines: &[Line]) {
    let records: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| match line {
            Line::Record(record) | Line::Misplaced(record) => Some((index, record.as_ref())),
            Line::Damaged(_) | Line::Skipped => None,
        })
        .collect();
    let marks: Vec<_> = records
        .iter()
        .filter_map(|(index, record)| match &record.event {
            LogEvent::SecretSeen {
                length,
                starts_with,
                ends_with,
                ..
            } if !starts_with.is_empty() && !ends_with.is_empty() => Some((
                *index,
                usize::try_from(*length).ok()?,
                starts_with,
                ends_with,
            )),
            _ => None,
        })
        .collect();
    if marks.is_empty() {
        return;
    }
    let values: Vec<_> = records
        .iter()
        .filter_map(|(index, record)| Some((*index, serde_json::to_value(record).ok()?)))
        .collect();
    for (at, length, starts, ends) in marks {
        let mut texts = Vec::new();
        for (_, value) in values.iter().filter(|(index, _)| *index < at) {
            json_strings(value, &mut texts);
        }
        if let [span] = find_spans(&texts, starts, ends, Some(length)).as_slice() {
            crate::session::hold_entered(span);
        }
    }
}
