//! At a confirmed turn boundary, keep the trailing response visible and
//! disclose the preceding work as one unit. Each leaf keeps its own row ID.
use super::*;

fn assistant_prose(row: &Row) -> bool {
    matches!(&row.kind, RowKind::Content { block, reasoning: false, .. }
        if block.kind == BlockKind::Assistant)
}

fn requires_attention(
    row: &Row,
    tools: &HashMap<&str, &vela_core::activity::ToolActivity>,
) -> bool {
    match &row.kind {
        RowKind::Status(_)
        | RowKind::Footer {
            interrupted: true, ..
        } => true,
        RowKind::ToolGroup {
            running, failed, ..
        } => *running > 0 || *failed > 0,
        RowKind::Content { block, .. } => {
            block.interrupted
                || (tool_row(row)
                    && tools
                        .get(block.id.as_ref())
                        .is_none_or(|tool| tool.mandatory))
        }
        _ => false,
    }
}

pub(super) fn apply(
    mut rows: Vec<Row>,
    tools: &HashMap<&str, &vela_core::activity::ToolActivity>,
    ui: &TranscriptUi,
    busy: bool,
) -> Vec<Row> {
    let mut headers = Vec::new();
    let mut offset = 0;
    let len = rows.len();
    for turn in rows.chunk_by_mut(|_, next| !matches!(next.kind, RowKind::User(_))) {
        let start = offset;
        offset += turn.len();
        // The wire format has no final-prose marker. A busy tail can still
        // emit another tool after its latest prose; wait for settlement.
        if busy && offset == len {
            continue;
        }
        let [prompt, body @ ..] = turn else { continue };
        let RowKind::User(user) = &prompt.kind else {
            continue;
        };
        let Some((footer, preceding)) = body.split_last() else {
            continue;
        };
        let RowKind::Footer {
            interrupted: false,
            duration,
            ..
        } = &footer.kind
        else {
            continue;
        };

        // Preserve the whole trailing prose sequence across Markdown blocks.
        let answer = preceding
            .iter()
            .rposition(|row| !assistant_prose(row))
            .map_or(0, |last_work| last_work + 1);
        if answer == preceding.len() {
            continue;
        }
        let work = &preceding[..answer];
        let groups = work
            .iter()
            .filter(|row| matches!(row.kind, RowKind::ToolGroup { .. }))
            .count();
        // A lone disclosure already provides the same access in one click.
        if groups == 0
            || (groups == 1 && !work.iter().any(assistant_prose))
            || work.iter().any(|row| requires_attention(row, tools))
        {
            continue;
        }

        let id = SharedString::from(format!("turn-work:{}", user.message_id));
        // A reader inspecting a call during streaming keeps that context when
        // the turn settles. An explicit whole-turn choice takes precedence.
        let open = ui.tool_groups.get(&id).copied().unwrap_or_else(|| {
            work.iter().any(|row| {
                matches!(
                    &row.kind,
                    RowKind::ToolGroup { open: true, .. } | RowKind::Reasoning { open: true, .. }
                ) || (tool_row(row) && !row.hidden)
            })
        });
        let title = duration.map_or_else(
            || "Completed work".to_owned(),
            |ms| format!("Worked for {}", format_answer_duration(ms)),
        );
        headers.push((
            start + 1,
            Row {
                id,
                before: work[0].before,
                after: 0.,
                presentation: 0,
                hidden: false,
                summary: None,
                kind: RowKind::ToolGroup {
                    icon: None,
                    title: title.into(),
                    count: groups,
                    running: 0,
                    failed: 0,
                    active: false,
                    open,
                },
            },
        ));
        if !open {
            for row in &mut body[..answer] {
                row.hidden = true;
            }
        }
        // The elapsed-time disclosure belongs to the first visible line
        // below it. Expanded work retains normal spacing before the answer.
        body[if open { 0 } else { answer }].before = 6.;
    }
    if headers.is_empty() {
        return rows;
    }
    let mut result = Vec::with_capacity(rows.len() + headers.len());
    let mut headers = headers.into_iter().peekable();
    for (index, row) in rows.into_iter().enumerate() {
        if let Some((_, header)) = headers.next_if(|(start, _)| *start == index) {
            result.push(header);
        }
        result.push(row);
    }
    result
}
