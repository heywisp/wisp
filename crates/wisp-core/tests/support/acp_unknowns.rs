use wisp_protocol::log::{JsonType, UnknownKind, UnknownRecord};

pub(crate) fn record(kind: UnknownKind, count: usize, types: &[JsonType]) -> UnknownRecord {
    UnknownRecord {
        kind,
        request: kind == UnknownKind::UnknownMethod,
        count,
        types: types.to_vec(),
        replay: false,
        method: None,
    }
}

pub(crate) fn unknown_and_method(
    after_open: Option<UnknownRecord>,
    on_tool_update: Option<UnknownRecord>,
) -> Vec<(Option<&'static str>, UnknownRecord)> {
    use JsonType::*;
    use UnknownKind::*;

    let row = |kind, count, types: &[JsonType]| (None, record(kind, count, types));
    let mut out = vec![
        row(UnknownField, 5, &[Bool, Array, Object]),
        row(UnknownField, 1, &[Number]),
    ];
    out.extend(after_open.map(|r| (None, r)));
    out.extend([
        row(UnknownUpdate, 4, &[String, Array]),
        row(UnknownField, 2, &[Null, Object]),
        row(UnknownContent, 3, &[String]),
        row(UnknownField, 1, &[String]),
        row(UnknownContent, 2, &[String]),
    ]);
    out.extend(on_tool_update.map(|r| (None, r)));
    out.extend([
        row(UnknownField, 1, &[Array]),
        (
            Some("fs/read_text_file"),
            record(UnknownMethod, 1, &[String]),
        ),
        row(UnknownMethod, 2, &[Number, Array]),
        row(UnknownField, 1, &[Number]),
        row(UnknownField, 1, &[Bool]),
    ]);
    out
}
