use super::*;
use crate::statusline::Statuslines;
use zess_plugin::PreviewArea;
use zess_protocol::{
    BufferKind, BufferSummary, LanguageServerCapabilities, ProjectDocumentEdit, SessionSnapshot,
    document::{DocumentEvent, DocumentHistory, DocumentSnapshot},
};
use zess_ui::{Frame, FrameRow, MouseEvent, MouseKind};

const VIEW: u64 = 42;

fn navigate(
    page: &mut ExcerptView,
    docs: &mut Documents,
    command: zess_text::TextCommand,
    count: Option<usize>,
) {
    let motion = zess_text::ExcerptMotion::new(command, count, 0).unwrap();
    page.navigate(docs, motion, command.starts_jump()).unwrap();
}

fn load(documents: &mut Documents, buffer_id: u64, version: u64, value: &str) {
    documents.open(buffer_id);
    documents.requests();
    let update = documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id,
        version,
        text: value.into(),
        modified: true,
        language: None,
        path: None,
        readonly: false,
        history: DocumentHistory::default(),
    }));
    assert!(update.error.is_none());
}

fn edit(buffer_id: u64, ranges: Vec<Range<usize>>) -> ProjectDocumentEdit {
    ProjectDocumentEdit {
        buffer_id,
        version: 1,
        modified_before_edit: false,
        ranges,
    }
}

fn page(documents: &mut Documents, edits: Vec<ProjectDocumentEdit>) -> ExcerptView {
    let transaction = ProjectTransaction {
        id: ProjectTransactionId(1),
        title: "Rename".into(),
        documents: edits,
    };
    let mut page = ExcerptView::new(VIEW, transaction, ProjectEditsPosition::default()).unwrap();
    page.sync(documents).unwrap();
    page
}

fn draw(page: &mut ExcerptView, documents: &mut Documents, width: usize, wrap: bool) -> Frame {
    draw_with_indicator(page, documents, width, wrap.then_some(""))
}

fn draw_with_indicator(
    page: &mut ExcerptView,
    documents: &mut Documents,
    width: usize,
    indicator: Option<&str>,
) -> Frame {
    let state = SessionSnapshot {
        text_options: serde_json::json!({"gutter": false, "soft-wrap": indicator.is_some(), "wrap-indicator": indicator}),
        workspace_root: "/project".into(),
        buffers: [1, 2]
            .map(|id| BufferSummary {
                id,
                kind: BufferKind::Text {
                    path: Some(format!("/project/{id}.rs")),
                },
                modified: true,
                deleted: false,
                lsp: LanguageServerCapabilities::default(),
                diagnostics: None,
            })
            .into(),
        ..Default::default()
    };
    let area = PreviewArea {
        x: 0,
        y: 0,
        width,
        height: 14,
    };
    let mut frame = Frame {
        rows: vec![FrameRow::default(); area.height],
        ..Default::default()
    };
    page.render(
        &mut frame,
        area,
        documents,
        true,
        &state,
        (None, &mut Statuslines::default()),
    );
    frame
}

fn pointer(page: &mut ExcerptView, docs: &mut Documents, kind: MouseKind, column: u16, row: u16) {
    assert!(
        page.mouse(&MouseEvent { kind, column, row }, 1, docs)
            .unwrap()
    );
}

#[test]
fn projected_rows_skip_hidden_lines_and_drag_stays_in_one_excerpt() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
    load(&mut docs, 2, 1, "second");
    let mut page = page(
        &mut docs,
        vec![edit(1, vec![0..1, 2..3, 20..20]), edit(2, vec![0..1, 2..3])],
    );
    let frame = draw(&mut page, &mut docs, 20, false);
    let lines: Vec<String> = frame
        .rows
        .iter()
        .map(|row| row.spans.iter().map(|span| span.text.as_str()).collect())
        .collect();
    assert!(lines[0].starts_with("1.rs"));
    assert_eq!(
        lines[1..8]
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>(),
        ["a", "b", "c", "d", "…", "i", "j"]
    );
    assert_eq!(lines[8].trim(), "−");
    assert!(lines[9].starts_with("2.rs"));
    assert_eq!(lines[10].trim(), "second");
    assert_eq!(frame.cursor, Some((1, 1)));
    pointer(&mut page, &mut docs, MouseKind::Press, 1, 3);
    pointer(&mut page, &mut docs, MouseKind::Drag, 1, 6);
    assert_eq!(docs.position(1, VIEW), Some((2, 0)));
    pointer(&mut page, &mut docs, MouseKind::Press, 1, 5);
    pointer(&mut page, &mut docs, MouseKind::Press, 1, 9);
    assert_eq!(page.active_document().buffer_id, 1);
    assert_eq!(docs.position(1, VIEW), Some((2, 0)));
    pointer(&mut page, &mut docs, MouseKind::Press, 3, 10);
    assert_eq!(page.active_document().buffer_id, 2);
    assert_eq!(docs.position(2, VIEW), Some((0, 2)));
}

#[test]
fn changes_keep_their_own_jump_targets_and_splits_keep_independent_selections() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
    load(&mut docs, 2, 1, "second");
    let mut page = page(
        &mut docs,
        vec![edit(1, vec![0..1, 2..3, 20..20]), edit(2, vec![0..1, 2..3])],
    );
    page.move_change(&mut docs, true, 1).unwrap();
    assert_eq!(docs.position(1, VIEW), Some((1, 0)));
    let split = page.duplicate(43, &mut docs);
    page.move_change(&mut docs, true, 1).unwrap();
    assert_eq!(docs.position(1, VIEW), Some((10, 0)));
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::MoveDown,
        Some(1),
    );
    assert_eq!(page.active_document().buffer_id, 2);
    assert_eq!(docs.position(2, VIEW), Some((0, 0)));
    assert_eq!(split.active_document().buffer_id, 1);
    assert_eq!(docs.position(1, 43), Some((1, 0)));
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::MoveUp,
        Some(1),
    );
    assert_eq!(docs.position(1, VIEW), Some((10, 0)));
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::MoveUp,
        Some(3),
    );
    assert_eq!(docs.position(1, VIEW), Some((3, 0)));
    assert_eq!(page.edit_range(&docs), Some(0..7));
}

#[test]
fn wrapped_clicks_and_cursor_use_source_characters_across_wide_cells() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "猫abcdefgh");
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 7..8])]);
    draw(&mut page, &mut docs, 6, true);
    pointer(&mut page, &mut docs, MouseKind::Press, 2, 2);
    let text = docs.text(1).unwrap();
    assert_eq!(text.view(VIEW).selection().primary().from(), 5);
    let frame = draw(&mut page, &mut docs, 6, true);
    assert_eq!(frame.cursor, Some((2, 2)));
}

#[test]
fn an_unseen_revision_cannot_anchor_an_edit_in_a_newer_document() {
    let mut docs = Documents::default();
    let mut page = page(&mut docs, vec![edit(1, vec![2..3, 4..4])]);
    assert!(!page.ready());
    load(&mut docs, 1, 2, "unrelated");
    page.sync(&mut docs).unwrap();
    assert!(!page.ready());
    assert!(page.edit_range(&docs).is_none());
    let frame = draw(&mut page, &mut docs, 30, true);
    assert!(frame.cursor.is_none());
    assert!(
        frame.rows[1]
            .spans
            .iter()
            .all(|span| !span.text.contains("unrelated"))
    );
}

#[test]
fn restoring_a_page_uses_mapped_characters_and_preserves_a_zero_width_deletion() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc");
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 2..2])]);
    page.move_change(&mut docs, true, 1).unwrap();
    load(&mut docs, 1, 2, "猫\na\nb\nc");
    page.sync(&mut docs).unwrap();

    let bytes = serde_json::to_vec(&page.content(&docs)).unwrap();
    let LayerContent::ProjectEdits {
        transaction,
        position,
    } = serde_json::from_slice(&bytes).unwrap()
    else {
        panic!("workspace state should retain the excerpt layer");
    };
    assert_eq!(transaction.documents[0].version, 2);
    assert_eq!(transaction.documents[0].ranges, [2..3, 4..4]);
    let mut restored = ExcerptView::new(43, transaction, position).unwrap();
    restored.sync(&mut docs).unwrap();
    assert_eq!(docs.position(1, 43), Some((2, 0)));
    let frame = draw(&mut restored, &mut docs, 20, false);
    assert_eq!(frame.cursor, Some((1, 3)));
    assert_eq!(frame.rows[3].spans[0].text, "−");
}

#[test]
fn deleting_the_last_visible_newline_cannot_join_an_unseen_line() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 20..20])]);
    draw(&mut page, &mut docs, 20, false);
    pointer(&mut page, &mut docs, MouseKind::Press, 2, 3);
    assert_eq!(docs.position(1, VIEW), Some((2, 1)));
    assert!(
        docs.execute(1, VIEW, zess_text::TextCommand::Delete)
            .is_err()
    );
    assert_eq!(
        docs.text(1).unwrap().text(),
        "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n"
    );
}

#[test]
fn opening_a_line_at_an_excerpt_edge_keeps_it_editable_across_splits_and_restore() {
    use zess_protocol::document::DocumentRequest;
    use zess_text::TextCommand;

    let mut docs = Documents::default();
    let source = "a\nb\nc\nhidden";
    load(&mut docs, 1, 1, source);
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 1..2])]);
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::GotoFileEnd,
        None,
    );
    assert_eq!(docs.position(1, VIEW), Some((2, 0)));
    docs.execute(1, VIEW, TextCommand::OpenBelow).unwrap();
    page.sync(&mut docs).unwrap();
    assert_eq!(draw(&mut page, &mut docs, 20, false).cursor, Some((1, 4)));
    docs.input(1, VIEW, "x").unwrap();
    docs.execute(1, VIEW, TextCommand::Escape).unwrap();
    page.sync(&mut docs).unwrap();
    let mut split = page.duplicate(43, &mut docs);
    assert_eq!(draw(&mut split, &mut docs, 20, false).cursor, Some((1, 4)));
    assert_eq!(docs.text(1).unwrap().text(), "a\nb\nc\nx\nhidden");

    while let [
        DocumentRequest::Edit {
            sequence,
            base_version,
            ..
        }
        | DocumentRequest::History {
            sequence,
            base_version,
            ..
        },
    ] = docs.requests().as_slice()
    {
        let applied = docs.receive(DocumentEvent::Applied {
            buffer_id: 1,
            sequence: *sequence,
            version: base_version + 1,
            modified: true,
        });
        assert!(applied.error.is_none());
    }
    let version = docs.synchronized_version(1).unwrap();
    let LayerContent::ProjectEdits {
        transaction,
        position,
    } = page.content(&docs)
    else {
        panic!("the page should retain the transaction");
    };
    let mut attached = Documents::default();
    load(&mut attached, 1, version, "a\nb\nc\nx\nhidden");
    let mut restored = ExcerptView::new(44, transaction, position).unwrap();
    restored.sync(&mut attached).unwrap();
    let frame = draw(&mut restored, &mut attached, 20, false);
    assert_eq!(frame.cursor, Some((1, 4)));
    assert!(frame.rows[5].spans.is_empty());
    docs.execute(1, VIEW, TextCommand::Undo).unwrap();
    page.sync(&mut docs).unwrap();
    assert_eq!(docs.text(1).unwrap().text(), source);
}

#[test]
fn splits_and_jumps_reveal_the_cursor_after_rewrapping_but_keep_manual_scroll_at_the_same_size() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, &"x".repeat(80));
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 79..80])]);
    page.move_change(&mut docs, true, 1).unwrap();
    assert_eq!(draw(&mut page, &mut docs, 100, true).cursor, Some((80, 1)));
    let wide = page.jump(&mut docs).unwrap();
    let mut split = page.duplicate(43, &mut docs);
    assert_eq!(draw(&mut split, &mut docs, 6, true).cursor, Some((5, 13)));
    page.move_change(&mut docs, false, 1).unwrap();
    draw(&mut page, &mut docs, 6, true);
    assert!(page.restore_jump(&wide, &mut docs));
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((5, 13)));
    pointer(&mut page, &mut docs, MouseKind::ScrollUp, 1, 1);
    let scrolled = draw(&mut page, &mut docs, 6, true);
    assert!(scrolled.cursor.is_none());
    let narrow = page.jump(&mut docs).unwrap();
    page.move_change(&mut docs, false, 1).unwrap();
    draw(&mut page, &mut docs, 6, true);
    assert!(page.restore_jump(&narrow, &mut docs));
    assert_eq!(draw(&mut page, &mut docs, 6, true).rows, scrolled.rows);
}

#[test]
fn change_and_boundary_jumps_center_visible_and_offscreen_rows_across_wrapped_files() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, &"x".repeat(79));
    load(&mut docs, 2, 1, &"y".repeat(79));
    let mut page = page(
        &mut docs,
        vec![edit(1, vec![0..1, 78..79]), edit(2, vec![0..1, 78..79])],
    );
    draw(&mut page, &mut docs, 6, true);
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::GotoFileEnd,
        None,
    );
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((1, 6)));
    // The previous edit is already visible, two rows above across the file header.
    page.move_change(&mut docs, false, 1).unwrap();
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((4, 6)));
    page.move_change(&mut docs, true, 2).unwrap();
    assert_eq!(page.active_document().buffer_id, 2);
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((4, 6)));
    pointer(&mut page, &mut docs, MouseKind::ScrollDown, 4, 6);
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((4, 6)));
    pointer(&mut page, &mut docs, MouseKind::ScrollUp, 4, 6);
    assert_eq!(draw(&mut page, &mut docs, 6, true).cursor, Some((4, 7)));
}

#[test]
fn counted_boundary_motion_skips_headers_separators_and_hidden_lines() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
    load(&mut docs, 2, 1, "last\nline");
    let mut page = page(
        &mut docs,
        vec![edit(1, vec![0..1, 20..20]), edit(2, vec![0..1, 1..2])],
    );
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::GotoFileEnd,
        None,
    );
    assert_eq!(page.active_document().buffer_id, 2);
    assert_eq!(docs.position(2, VIEW), Some((1, 0)));
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::GotoFileStart,
        Some(4),
    );
    assert_eq!(page.active_document().buffer_id, 1);
    assert_eq!(docs.position(1, VIEW), Some((8, 0)));
    navigate(
        &mut page,
        &mut docs,
        zess_text::TextCommand::GotoFileStart,
        None,
    );
    assert_eq!(docs.position(1, VIEW), Some((0, 0)));
}

#[test]
fn a_pending_top_file_keeps_its_saved_row_until_its_real_height_is_known() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "a\nb\nc\nd\ne");
    load(&mut docs, 2, 1, "second");
    let mut page = page(
        &mut docs,
        vec![edit(1, vec![4..5, 5..6]), edit(2, vec![0..1, 2..3])],
    );
    page.move_change(&mut docs, true, 2).unwrap();
    draw(&mut page, &mut docs, 50, false);
    let LayerContent::ProjectEdits {
        transaction,
        mut position,
    } = page.content(&docs)
    else {
        panic!("an excerpt layer should keep its position");
    };
    position.excerpts.top_file = 0;
    position.excerpts.top_row = 4;
    let mut attached = Documents::default();
    load(&mut attached, 2, 1, "second");
    let mut restored = ExcerptView::new(43, transaction, position).unwrap();
    restored.sync(&mut attached).unwrap();
    let waiting = draw(&mut restored, &mut attached, 20, false);
    assert_eq!(waiting.cursor, Some((1, 2)));
    load(&mut attached, 1, 1, "a\nb\nc\nd\ne");
    restored.sync(&mut attached).unwrap();
    let ready = draw(&mut restored, &mut attached, 20, false);
    assert_eq!(ready.cursor, Some((1, 3)));
    assert!(ready.rows[0].spans.iter().any(|span| span.text == "d"));
}

#[test]
fn returning_from_the_full_file_reveals_a_cursor_moved_by_new_lines_above_it() {
    use zess_text::TextCommand;
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "visible");
    let mut page = page(&mut docs, vec![edit(1, vec![0..1, 1..2])]);
    let original = draw(&mut page, &mut docs, 20, false);
    assert_eq!(original.cursor, Some((1, 1)));
    let jump = page.jump(&mut docs).unwrap();
    docs.execute(1, 43, TextCommand::Count2).unwrap();
    docs.execute(1, 43, TextCommand::Count0).unwrap();
    docs.execute(1, 43, TextCommand::OpenAbove).unwrap();
    docs.execute(1, 43, TextCommand::Escape).unwrap();
    page.sync(&mut docs).unwrap();
    assert!(page.restore_jump(&jump, &mut docs));
    let frame = draw(&mut page, &mut docs, 20, false);
    assert_eq!(docs.position(1, VIEW), Some((20, 0)));
    let (_, row) = frame.cursor.unwrap();
    let line: String = frame.rows[usize::from(row)]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(line.trim(), "visible");
}

#[test]
fn split_and_restored_results_keep_inline_history_and_the_original_unsaved_marker() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "first");
    load(&mut docs, 2, 1, "second");
    let mut first = edit(1, vec![0..1, 2..3]);
    first.modified_before_edit = true;
    let mut page = page(&mut docs, vec![first, edit(2, vec![0..1, 2..3])]);
    page.accept_inline_edit(ProjectTransactionId(2));
    let split = page.duplicate(43, &mut docs);
    let json = serde_json::to_vec(&split.content(&docs)).unwrap();
    let LayerContent::ProjectEdits {
        transaction,
        position,
    } = serde_json::from_slice(&json).unwrap()
    else {
        panic!("a split should retain its excerpt layer");
    };
    let mut restored = ExcerptView::new(44, transaction.clone(), position).unwrap();
    restored.update(transaction).unwrap();
    restored.sync(&mut docs).unwrap();
    assert!(restored.owns_transaction(ProjectTransactionId(1)));
    assert!(restored.owns_transaction(ProjectTransactionId(2)));
    assert!(!restored.owns_transaction(ProjectTransactionId(3)));
    let frame = draw(&mut restored, &mut docs, 60, false);
    let header = |row: usize| {
        frame.rows[row]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>()
    };
    assert!(header(0).contains("[unsaved before edit]"));
    assert!(!header(2).contains("[unsaved before edit]"));
}

#[test]
fn wrapped_edits_highlight_only_changed_characters_and_mark_the_deletion_at_the_wrap_boundary() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "xABCDE猫fghiJKLMN");
    let mut page = page(&mut docs, vec![edit(1, vec![6..6, 6..9, 8..10])]);
    docs.text_mut(1).unwrap().select_at(VIEW, 0, false);
    let frame = draw_with_indicator(&mut page, &mut docs, 7, Some("↪"));
    let styled = |role: &str| {
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| span.style == role)
            .map(|span| span.text.as_str())
            .collect::<String>()
    };
    assert_eq!(styled("diff.added.word"), "猫fgh");
    assert_eq!(styled("diff.added").trim_end(), "ABCDEiJKLMN");
    assert_eq!(styled(zess_ui::SELECTION_STYLE), "x");
    assert_eq!(styled(zess_ui::WRAP_INDICATOR_STYLE), "↪↪↪");
    assert_eq!(styled("deleted"), "−");
    assert_eq!(frame.rows[2].spans[0].text, "−");
    page.move_change(&mut docs, true, 3).unwrap();
    assert_eq!(
        docs.text(1)
            .unwrap()
            .view(VIEW)
            .selection()
            .primary()
            .from(),
        8
    );
}

#[test]
fn deletion_on_a_wrapped_eof_marks_only_the_empty_final_row_without_tinting_the_text() {
    let mut docs = Documents::default();
    load(&mut docs, 1, 1, "abcde");
    let mut page = page(&mut docs, vec![edit(1, std::iter::once(5..5).collect())]);
    let frame = draw(&mut page, &mut docs, 6, true);
    assert_eq!(frame.rows[1].spans[0].text, " ");
    assert_eq!(frame.rows[2].spans[0].text, "−");
    assert_eq!(frame.cursor, Some((1, 2)));
    assert!(
        frame.rows[1]
            .spans
            .iter()
            .all(|span| !span.style.starts_with("diff.") && span.base_style.is_none())
    );
}
