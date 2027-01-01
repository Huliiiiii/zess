use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr;
use zess_git::patch::PatchRow;
use zess_protocol::{
    TextRange,
    document::{DocumentEvent, DocumentRequest, DocumentSnapshot},
    workspace_view::DocumentViewState,
};

use super::*;

fn unstaged_diff_with_matching_context() -> (Editor, Documents) {
    let mut context = String::new();
    for line in 2..=41 {
        writeln!(context, "context {line:02}")
            .expect("writing a line number to a String should succeed");
    }
    let (editor, mut documents) = unstaged_comparison(
        format!("old opening\n{context}"),
        format!("new opening\n{context}"),
    );
    let pane = editor.pane;
    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.goto_line(pane.view_id, 27);
            Ok(TextEffect::default())
        })
        .unwrap();
    (editor, documents)
}

fn unstaged_comparison(baseline: String, current: String) -> (Editor, Documents) {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Unstaged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: IndexSnapshot {
                staged: None,
                index: serde_json::from_value(serde_json::json!({
                    "index": "/repo/.git/index",
                    "path": "note.txt",
                    "entry": null,
                }))
                .unwrap(),
                text: baseline,
            },
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        path: None,
        text: current,
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !editor.poll_comparison(&documents) {
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
    (editor, documents)
}

#[test]
fn replacing_the_index_keeps_the_previous_layout_but_blocks_restore_until_the_diff_is_ready() {
    let (mut editor, mut documents) = unstaged_diff_with_matching_context();
    let original = editor.published.index.text();
    let previous_rows = editor.section_len(&documents, Layout::Unified);
    let current = documents.text(editor.pane.buffer_id).unwrap().text();
    let Source::Worktree(index) = &editor.source else {
        panic!("the unstaged diff should compare the worktree to the index");
    };
    editor.set_baseline(IndexSnapshot {
        staged: None,
        index: index.clone(),
        text: current.clone(),
    });

    assert_eq!(editor.published.index.text(), original);
    assert_eq!(
        editor.section_len(&documents, Layout::Unified),
        previous_rows
    );
    assert!(
        editor
            .restore_hunk_at(SectionSource::Current, 0, &mut documents)
            .is_err()
    );
    assert_eq!(
        documents.text(editor.pane.buffer_id).unwrap().text(),
        current
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !editor.section_layout_ready(&documents) {
        assert_eq!(editor.published.index.text(), original);
        assert_eq!(
            editor.section_len(&documents, Layout::Unified),
            previous_rows
        );
        assert!(std::time::Instant::now() < deadline);
        editor.poll_comparison(&documents);
        std::thread::yield_now();
    }
    assert_eq!(editor.published.index.text(), current);
    let current_rows = documents.line_count(editor.pane.buffer_id).unwrap();
    assert_ne!(previous_rows, current_rows);
    assert_eq!(
        editor.section_len(&documents, Layout::Unified),
        current_rows
    );
}

#[test]
fn project_diff_keeps_highlights_during_an_index_refresh_until_the_worktree_changes() {
    let (mut editor, mut documents) = unstaged_diff_with_matching_context();
    let pane = editor.pane;
    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 1..2, "    context 02\n".into())
        })
        .unwrap();
    let wait = |editor: &mut Editor, documents: &Documents| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !editor.section_layout_ready(documents) {
            assert!(
                std::time::Instant::now() < deadline,
                "Git comparison did not finish"
            );
            editor.poll_section(documents);
            std::thread::yield_now();
        }
    };
    let render = |editor: &mut Editor, documents: &mut Documents| {
        let mut frame = Frame {
            width: 48,
            height: 4,
            rows: vec![FrameRow::default(); 4],
            ..Frame::default()
        };
        let viewport = SectionViewport {
            file_side: None,
            filler_char: ' ',
            line_numbers: LineNumbers::Absolute,
            body: PreviewArea {
                x: 0,
                y: 0,
                width: 48,
                height: 4,
            },
            first_display_row: 0,
            layout: Layout::Unified,
        };
        editor.render_section(&mut frame, documents, viewport, false, None);
        frame.rows
    };
    wait(&mut editor, &documents);
    let before = render(&mut editor, &mut documents);
    for (row, text) in [(1, "new"), (3, "    ")] {
        assert!(
            before[row]
                .spans
                .iter()
                .any(|span| span.text == text && span.style == "diff.added.word")
        );
    }

    let Source::Worktree(index) = &editor.source else {
        panic!("the unstaged diff should compare the worktree to the index");
    };
    editor.set_baseline(IndexSnapshot {
        staged: None,
        index: index.clone(),
        text: documents.text(pane.buffer_id).unwrap().text(),
    });
    assert_eq!(render(&mut editor, &mut documents), before);

    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 0..1, "new title\n".into())
        })
        .unwrap();
    let edited = render(&mut editor, &mut documents);
    assert!(
        !edited[1]
            .spans
            .iter()
            .any(|span| span.text == "new" && span.style == "diff.added.word")
    );
    for (row, text, role) in [
        (2, "context 02", "diff.deleted"),
        (3, "    context 02", "diff.added"),
    ] {
        assert!(edited[row].spans.iter().any(|span| {
            span.text == text && (span.style == role || span.base_style.as_deref() == Some(role))
        }));
        let word = format!("{role}.word");
        assert!(
            edited[row]
                .spans
                .iter()
                .all(|span| { span.style != word && span.base_style.as_deref() != Some(&word) })
        );
    }
    wait(&mut editor, &documents);
    let refreshed = render(&mut editor, &mut documents);
    assert!(
        refreshed[1]
            .spans
            .iter()
            .any(|span| span.text.trim() == "title" && span.style == "diff.added.word")
    );
    assert!(
        refreshed[2]
            .spans
            .iter()
            .any(|span| span.text == "    context 02" && span.style.is_empty())
    );
}

#[test]
fn resizing_the_unstaged_diff_keeps_both_sides_at_the_same_comparison_line() {
    let (mut editor, mut documents) = unstaged_diff_with_matching_context();
    for (width, height) in [(82, 25), (124, 40)] {
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: usize::from(width),
            height: usize::from(height),
        };
        let mut frame = Frame {
            width,
            height,
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render(&mut frame, area, true, &mut documents, "", None);
        let first_row: String = frame.rows[1]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        assert_eq!(
            first_row.matches("context 06").count(),
            2,
            "{width}x{height}: {first_row}"
        );
        let (column, row) = frame
            .cursor
            .expect("the worktree cursor should stay visible");
        assert!(usize::from(column) >= area.split_preview().1.x);
        assert_eq!(row, 23);
    }
}

fn split_diff_with_inserted_lines() -> (Editor, Documents, PreviewArea) {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let mut context = String::new();
    for line in 2..=12 {
        writeln!(context, "context {line:02}")
            .expect("writing a line number to a String should succeed");
    }
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "abcd".into(),
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: format!("context 01\n{context}"),
            patch_revision: Some(1),
            hunks: vec![StagedHunk {
                change: LineChange {
                    original: 1..1,
                    modified: 1..4,
                },
                rows: PatchRow(4)..=PatchRow(6),
            }],
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: format!("context 01\nadded A\nadded B\nadded C\n{context}"),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.goto_line(pane.view_id, 9);
            Ok(TextEffect::default())
        })
        .unwrap();
    assert!(editor.poll_comparison(&documents));

    (
        editor,
        documents,
        PreviewArea {
            x: 0,
            y: 0,
            width: 64,
            height: 7,
        },
    )
}

fn assert_split_origin_and_focus(
    editor: &mut Editor,
    documents: &mut Documents,
    area: PreviewArea,
    first: &str,
    focus: SectionSource,
) {
    let mut frame = Frame {
        width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
        height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
        rows: vec![FrameRow::default(); area.height],
        ..Frame::default()
    };
    editor.render(&mut frame, area, true, documents, "", None);
    let first_row: String = frame.rows[1]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(first_row.matches(first).count(), 2, "{first_row}");
    let (column, _) = frame.cursor.expect("the focused cursor should be visible");
    let cursor_side = if usize::from(column) < area.split_preview().1.x {
        SectionSource::Baseline
    } else {
        SectionSource::Current
    };
    assert_eq!(cursor_side, focus);
}

fn scroll_over_split_pane(editor: &mut Editor, documents: &mut Documents, pane: PreviewArea) {
    let event = MouseEvent {
        kind: MouseKind::ScrollDown,
        column: u16::try_from(pane.x + 8).expect("the fixture column fits the terminal width"),
        row: 2,
    };
    assert!(editor.mouse(&event, 1, documents).unwrap());
}

#[test]
fn scrolling_over_either_side_of_the_unstaged_diff_moves_both_sides() {
    let (mut editor, mut documents) = unstaged_diff_with_matching_context();
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 82,
        height: 25,
    };
    let (left, right) = area.split_preview();
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 06",
        SectionSource::Current,
    );
    for (hovered, first) in [(left, "context 07"), (right, "context 08")] {
        scroll_over_split_pane(&mut editor, &mut documents, hovered);
        assert_split_origin_and_focus(
            &mut editor,
            &mut documents,
            area,
            first,
            SectionSource::Current,
        );
    }
}

#[test]
fn focusing_either_side_keeps_the_split_diff_on_corresponding_source_lines() {
    let (mut editor, mut documents, area) = split_diff_with_inserted_lines();
    let pane = editor.pane;
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 03",
        SectionSource::Current,
    );
    editor.focus_side(SectionSource::Baseline, &mut documents);
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 03",
        SectionSource::Baseline,
    );
    editor
        .active_baseline_mut()
        .unwrap()
        .goto_line(BASELINE_VIEW, 8);
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 05",
        SectionSource::Baseline,
    );

    editor.focus_side(SectionSource::Current, &mut documents);
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 05",
        SectionSource::Current,
    );
    assert_eq!(
        documents.position(pane.buffer_id, pane.view_id),
        Some((9, 0))
    );
}

#[test]
fn scrolling_over_either_side_of_the_split_diff_preserves_focus_and_selection() {
    let (mut editor, mut documents, area) = split_diff_with_inserted_lines();
    let pane = editor.pane;
    let (left, right) = area.split_preview();
    let select = |text: &mut TextBuffer, view, row| {
        let start = text.line_to_char(row);
        text.select_at(view, start, false);
        text.select_at(view, start + 4, true);
        text.view(view).selection().clone()
    };
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 03",
        SectionSource::Current,
    );
    let current = documents
        .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
            select(text, pane.view_id, 7)
        })
        .unwrap();
    for (hovered, first) in [(left, "context 04"), (right, "context 05")] {
        scroll_over_split_pane(&mut editor, &mut documents, hovered);
        assert_split_origin_and_focus(
            &mut editor,
            &mut documents,
            area,
            first,
            SectionSource::Current,
        );
        assert_eq!(
            documents
                .text(pane.buffer_id)
                .unwrap()
                .view(pane.view_id)
                .selection(),
            &current
        );
    }

    editor.focus_side(SectionSource::Baseline, &mut documents);
    let baseline = select(editor.active_baseline_mut().unwrap(), BASELINE_VIEW, 6);
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 05",
        SectionSource::Baseline,
    );
    for (hovered, first) in [(right, "context 06"), (left, "context 07")] {
        scroll_over_split_pane(&mut editor, &mut documents, hovered);
        assert_split_origin_and_focus(
            &mut editor,
            &mut documents,
            area,
            first,
            SectionSource::Baseline,
        );
        assert_eq!(
            editor
                .active_baseline()
                .unwrap()
                .view(BASELINE_VIEW)
                .selection(),
            &baseline
        );
        assert_eq!(
            documents
                .text(pane.buffer_id)
                .unwrap()
                .view(pane.view_id)
                .selection(),
            &current
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Both layouts use the same changed lines so pointer selection, the staged range, and the restored live text can be compared across layouts."
)]
fn a_hunk_under_the_old_side_cursor_can_be_staged_and_restored_in_either_layout() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let baseline = "before\nold first\nold second\ncontext\nindex tail\n";
    let current = "before\nnew first\nnew second\ncontext\nlive tail\n";
    let open = |layout| {
        let mut editor = Editor::comparison(
            pane,
            GitComparison::Unstaged {
                target: DiffTarget {
                    path: "note.txt".into(),
                    original_path: None,
                },
                baseline: IndexSnapshot {
                    staged: None,
                    index: serde_json::from_value(serde_json::json!({
                        "index": "/repo/.git/index",
                        "path": "note.txt",
                        "entry": null,
                    }))
                    .unwrap(),
                    text: baseline.into(),
                },
            },
        );
        let mut documents = Documents::default();
        documents.open(pane.buffer_id);
        assert_eq!(
            documents.requests(),
            [DocumentRequest::Read {
                buffer_id: pane.buffer_id
            }]
        );
        documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
            buffer_id: pane.buffer_id,
            version: 1,
            modified: false,
            readonly: false,
            language: None,
            path: None,
            text: current.into(),
            history: zess_protocol::document::DocumentHistory::default(),
        }));
        documents
            .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !editor.poll_comparison(&documents) {
            assert!(
                std::time::Instant::now() < deadline,
                "Git comparison did not finish"
            );
            std::thread::yield_now();
        }

        editor.layout = layout;
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 64,
            height: 10,
        };
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render(&mut frame, area, true, &mut documents, "Loading", None);
        let (row, column) = frame
            .rows
            .iter()
            .enumerate()
            .find_map(|(row, content)| {
                let text: String = content
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect();
                let offset = text.find("old second")?;
                Some((row, text[..offset].width()))
            })
            .expect("the second deleted line should be visible");
        let click = MouseEvent {
            kind: MouseKind::Press,
            row: u16::try_from(row).expect("the fixture row fits the terminal height"),
            column: u16::try_from(column).expect("the fixture column fits the terminal width"),
        };
        assert!(editor.mouse(&click, 3, &mut documents).unwrap());
        assert_eq!(
            editor.cursor_hunk_side(&documents),
            Some(DiffSide::Unstaged)
        );

        (editor, documents)
    };

    for layout in [Layout::Split, Layout::Unified] {
        let (mut editor, mut documents) = open(layout);
        editor.stage_hunk(&mut documents).unwrap();
        let requests = documents.requests();
        let [DocumentRequest::Stage { request, .. }] = requests.as_slice() else {
            panic!("expected a stage request for the hunk, got {requests:?}");
        };
        assert_eq!(
            request.changes,
            [LineChange {
                original: 1..3,
                modified: 1..3
            }]
        );
        assert!(editor.restore_hunk(&mut documents).is_err());
        assert_eq!(documents.text(pane.buffer_id).unwrap().text(), current);

        let (mut editor, mut documents) = open(layout);
        editor.restore_hunk(&mut documents).unwrap();
        assert_eq!(
            documents.text(pane.buffer_id).unwrap().text(),
            "before\nold first\nold second\ncontext\nlive tail\n"
        );
        documents
            .execute(pane.buffer_id, pane.view_id, zess_text::TextCommand::Undo)
            .unwrap();
        assert_eq!(documents.text(pane.buffer_id).unwrap().text(), current);
    }
}

fn staged_comparison(baseline: &str, current: &str) -> (Editor, Documents) {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "abcd".into(),
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: baseline.into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: current.into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    editor.published.publish(
        documents.text(pane.buffer_id).unwrap(),
        pane.view_id,
        AlignedChange::project(compare_lines(baseline, current)).into(),
    );
    (editor, documents)
}

#[test]
fn switching_comparisons_tracks_shared_rows_and_context_after_insertions() {
    let baseline = "aaa\nbbb\nsame\nextra\nlast";
    let current = "xxx\nyyy\nzzz\nsame\nlast";
    let (editor, documents) = staged_comparison(baseline, current);
    for (old, new) in [(1, 1), (2, 3), (4, 4)] {
        assert_eq!(
            editor.map_section_line(SectionSource::Baseline, old, &documents),
            new
        );
        assert_eq!(
            editor.map_section_line(SectionSource::Current, new, &documents),
            old
        );
    }
    assert_eq!(
        editor.map_section_line(SectionSource::Current, 2, &documents),
        2
    );
    assert_eq!(
        editor.map_section_line(SectionSource::Baseline, 3, &documents),
        4
    );
}

#[test]
fn trailing_split_padding_maps_selection_to_eof_and_cursor_to_the_last_line() {
    let (mut editor, documents) = staged_comparison("aaa\nbbb\nccc\n", "xxx\nyyy");
    let current = documents.text(editor.pane.buffer_id).unwrap();
    editor.published.section_diff = Some(Rc::new(section_diff::SectionDiff::new(
        &editor.published.index,
        current,
        &editor.published.changes,
        false,
    )));
    editor.focus = DiffFocus::Baseline;
    editor.published.index.goto_line(BASELINE_VIEW, 2);
    assert_eq!(editor.source_line(&documents).unwrap(), 1);
    for offset in [9, 12] {
        assert_eq!(
            editor.unified_boundary(
                &documents,
                Layout::Split,
                SectionSource::Baseline,
                offset,
                false
            ),
            (7, offset)
        );
    }
}

#[test]
fn worktree_hunk_motion_and_stage_advance_center_offscreen_destinations() {
    let context = "context\n".repeat(20);
    let baseline = format!("{context}old one\n{context}old two\n{context}");
    let current = format!("{context}new one\n{context}new two\n{context}");
    let (editor, mut documents) = staged_comparison(&baseline, &current);
    let pane = editor.pane;
    let text = documents.text_for_view(pane).unwrap();
    let lines = ComparisonLines::default();
    lines.set_changes(text, compare_lines(&baseline, &current));
    text.render(pane.view_id, 40, 11, true);

    lines
        .move_worktree_hunk(pane, HunkMotion::Next, &mut documents)
        .unwrap();
    let text = documents.text_for_view(pane).unwrap();
    assert_eq!(text.view(pane.view_id).cursor().0, 20);
    assert_eq!(text.render(pane.view_id, 40, 11, true).cursor.unwrap().1, 5);

    lines.advance_worktree_hunk(pane, &mut documents);
    let text = documents.text_for_view(pane).unwrap();
    assert_eq!(text.view(pane.view_id).cursor().0, 41);
    assert_eq!(text.render(pane.view_id, 40, 11, true).cursor.unwrap().1, 5);
}

#[test]
fn single_file_jumps_center_visible_hunks_and_reveal_both_sides_after_staging() {
    let opening = "opening\n".repeat(6);
    let context = "context\n".repeat(30);
    let old = format!(
        "{opening}old first\n{context}old one\nold two\nold three\nold four\n{context}old last"
    );
    let new = format!("{opening}new first\n{context}new one\nnew two\n{context}new last");
    for (layout, first_row, expected_row, last_old) in
        [(Layout::Split, 5, 4, 7), (Layout::Unified, 6, 7, 6)]
    {
        let (mut editor, mut documents) = unstaged_comparison(old.clone(), new.clone());
        editor.layout = layout;
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 100,
            height: 12,
        };
        let render = |editor: &mut Editor, documents: &mut Documents| {
            let mut frame = Frame {
                width: 100,
                height: 12,
                rows: vec![FrameRow::default(); area.height],
                ..Frame::default()
            };
            editor.render(&mut frame, area, true, documents, "", None);
            frame
        };
        let row = |frame: &Frame, marker: &str| {
            frame
                .rows
                .iter()
                .position(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.text.as_str())
                        .collect::<String>()
                        .contains(marker)
                })
                .expect("the target hunk should be visible")
        };
        let before = render(&mut editor, &mut documents);
        editor.move_hunk(HunkMotion::First, &mut documents).unwrap();
        let first = render(&mut editor, &mut documents);
        assert_eq!(row(&before, "new first"), first_row + 2);
        assert_eq!(row(&first, "new first"), first_row);

        editor.stage_hunk(&mut documents).unwrap();
        editor.advance_stage();
        let next = render(&mut editor, &mut documents);
        assert_eq!(next.cursor.unwrap().1, expected_row);
        assert_eq!(row(&next, "old four"), last_old);
        assert_eq!(row(&next, "new two"), usize::from(expected_row + 1));

        editor.move_hunk(HunkMotion::Last, &mut documents).unwrap();
        render(&mut editor, &mut documents);
        editor
            .move_hunk(HunkMotion::Previous, &mut documents)
            .unwrap();
        let previous = render(&mut editor, &mut documents);
        assert_eq!(previous.cursor.unwrap().1, expected_row);
    }
}

#[test]
fn project_diff_jumps_to_words_on_the_visible_source_rows() {
    let baseline = "before\nprevious\nvisible\nfollowing\n";
    let current = "before\nprevious\nvisible\nadded\nfollowing\n";
    let (mut editor, mut documents) = staged_comparison(baseline, current);
    editor.focus = DiffFocus::Baseline;
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 48,
        height: 2,
    };

    for layout in [Layout::Split, Layout::Unified] {
        let viewport = SectionViewport {
            file_side: None,
            filler_char: ' ',
            line_numbers: LineNumbers::Absolute,
            body: area,
            first_display_row: 2,
            layout,
        };
        // Scrolling the section leaves the original-side cursor below the visible rows.
        editor.published.index.goto_line(BASELINE_VIEW, 3);
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render_section(&mut frame, &mut documents, viewport, true, None);
        editor
            .published
            .index
            .execute_command(BASELINE_VIEW, "goto-word")
            .unwrap();
        frame.rows.fill(FrameRow::default());
        editor.render_section(&mut frame, &mut documents, viewport, true, None);

        assert!(
            frame.rows[0]
                .spans
                .iter()
                .any(|span| span.text == "aa" && span.style == "ui.virtual.jump-label")
        );
        editor
            .published
            .index
            .input_text(BASELINE_VIEW, "a")
            .unwrap();
        editor
            .published
            .index
            .input_text(BASELINE_VIEW, "a")
            .unwrap();
        let selection = editor
            .published
            .index
            .view(BASELINE_VIEW)
            .selection()
            .primary();
        let start = baseline.find("visible").unwrap();
        assert_eq!(
            (selection.from(), selection.to()),
            (start, start + "visible".len())
        );
    }
}

#[test]
fn project_diff_projects_a_readonly_selection_onto_its_visible_cells() {
    let baseline = "old\r\n\t界x\r\n";
    let current = "new-new\r\n\t界x\r\n";
    let (mut editor, mut documents) = staged_comparison(baseline, current);
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 48,
        height: 3,
    };
    let mut frame = Frame {
        width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
        height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
        rows: vec![FrameRow::default(); area.height],
        ..Frame::default()
    };
    let local = editor
        .published
        .index
        .view(BASELINE_VIEW)
        .selection()
        .primary();
    for (selection, baseline_focused, expected) in [
        (
            SectionSelection::Source {
                source: SectionSource::Baseline,
                range: 1..10,
            },
            false,
            ["ld ", "", "    界x "],
        ),
        (
            SectionSelection::Unified {
                layout: Layout::Unified,
                original: Some(1..5),
                current: Some(0..11),
            },
            true,
            ["ld ", "new-new ", "    界"],
        ),
    ] {
        editor.focus = DiffFocus::from_baseline(baseline_focused);
        frame.rows.fill(FrameRow::default());
        editor.render_section(
            &mut frame,
            &mut documents,
            SectionViewport {
                file_side: None,
                filler_char: ' ',
                line_numbers: LineNumbers::Absolute,
                body: area,
                first_display_row: 0,
                layout: Layout::Unified,
            },
            false,
            Some(&selection),
        );
        let selected_text = frame.rows.iter().map(|row| {
            row.spans
                .iter()
                .filter(|span| matches!(span.style.as_str(), "selection" | "diff.deleted.selected"))
                .map(|span| span.text.as_str())
                .collect::<String>()
        });
        assert_eq!(selected_text.collect::<Vec<_>>(), expected);
    }
    assert_eq!(frame.cursor, None);
    assert_eq!(
        editor
            .published
            .index
            .view(BASELINE_VIEW)
            .selection()
            .primary(),
        local
    );

    for (column, baseline_offset, current_offset) in [(7, 5, 9), (9, 6, 10), (20, 8, 12)] {
        let event = MouseEvent {
            kind: MouseKind::Drag,
            column,
            row: 2,
        };
        assert_eq!(
            editor.section_hit(&event, Some(SectionSource::Baseline)),
            Some((SectionSource::Baseline, baseline_offset))
        );
        assert_eq!(
            editor.section_hit(&event, None),
            Some((SectionSource::Current, current_offset))
        );
    }

    let gutter = MouseEvent {
        kind: MouseKind::Press,
        column: 2,
        row: 2,
    };
    assert!(editor.section_hit(&gutter, None).is_none());
}

#[test]
fn unstage_uses_the_selected_lines_in_select_mode_and_the_cursor_hunk_in_normal_mode() {
    use zess_protocol::resource::ProjectChange;

    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let rows = PatchRow(4)..=PatchRow(8);
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "abcd".into(),
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: "one\ntwo\n".into(),
            patch_revision: Some(2),
            hunks: vec![StagedHunk {
                change: LineChange {
                    original: 0..2,
                    modified: 0..2,
                },
                rows: rows.clone(),
            }],
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: "changed one\nchanged two\n".into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));

    editor.poll_section(&documents);
    let mut selection = DocumentViewState {
        ranges: vec![TextRange { anchor: 0, head: 4 }],
        primary: 0,
        mode: "select".into(),
        scroll: 0,
        horizontal_scroll: 0,
        wrapped_anchor: None,
    };
    documents
        .restore_view(pane.buffer_id, pane.view_id, &selection)
        .unwrap();
    assert_eq!(
        editor.staged_hunk_patch(&documents).unwrap().rows,
        std::slice::from_ref(&rows)
    );
    let ProjectChange::Unstage { ranges, .. } = editor.unstage_selection(&documents).unwrap()
    else {
        panic!("the selection only covers the first line");
    };
    assert_eq!(
        ranges,
        [LineChange {
            original: 0..1,
            modified: 0..1
        }]
    );

    selection.mode = "normal".into();
    documents
        .restore_view(pane.buffer_id, pane.view_id, &selection)
        .unwrap();
    let ProjectChange::Patch(patch) = editor.unstage_selection(&documents).unwrap() else {
        panic!("normal mode should unstage the whole hunk");
    };
    assert_eq!(patch.rows, std::slice::from_ref(&rows));

    selection.mode = "select".into();
    selection.ranges[0].head = 13;
    documents
        .restore_view(pane.buffer_id, pane.view_id, &selection)
        .unwrap();
    let ProjectChange::Patch(patch) = editor.unstage_selection(&documents).unwrap() else {
        panic!("the selection covers both lines of the staged hunk");
    };
    assert_eq!(patch.rows, std::slice::from_ref(&rows));

    editor.focus = DiffFocus::Baseline;
    editor.published.index.goto_line(BASELINE_VIEW, 1);
    assert_eq!(editor.staged_hunk_patch(&documents).unwrap().rows, [rows]);
}

#[test]
fn a_staged_deletion_of_repeated_text_is_rendered_at_its_patch_position() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: "first\nrepeat\nlast\n".into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
        .unwrap();

    // Either occurrence can be removed to produce the same Index text.
    for deleted in [1, 2] {
        let rows = PatchRow(4 + deleted)..=PatchRow(4 + deleted);
        let mut editor = Editor::comparison(
            pane,
            GitComparison::Staged {
                original_oid: "head".into(),
                staged_oid: "abcd".into(),
                target: DiffTarget {
                    path: "note.txt".into(),
                    original_path: None,
                },
                baseline: "first\nrepeat\nrepeat\nlast\n".into(),
                patch_revision: Some(2),
                hunks: vec![StagedHunk {
                    change: LineChange {
                        original: deleted..deleted + 1,
                        modified: deleted..deleted,
                    },
                    rows: rows.clone(),
                }],
            },
        );
        assert!(editor.poll_comparison(&documents));
        editor.layout = Layout::Unified;
        editor.focus = DiffFocus::Baseline;
        editor.published.index.goto_line(BASELINE_VIEW, deleted);
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 32,
            height: 8,
        };
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render(&mut frame, area, true, &mut documents, "Loading", None);
        let (_, row) = frame
            .cursor
            .expect("the focused deleted line should be visible");
        assert!(
            frame.rows[row as usize]
                .spans
                .iter()
                .any(|span| span.style == "diff.deleted.staged")
        );
        assert_eq!(editor.staged_hunk_patch(&documents).unwrap().rows, [rows]);
    }
}

fn project_with_intervening_insertion(
    head: &str,
    index: &str,
    live: &str,
) -> (CombinedSection, Editor, Editor, Documents) {
    let (mut staged, mut documents) = staged_comparison(head, index);
    staged.source = Source::Staged {
        original_oid: "head".into(),
        staged_oid: "abcd".into(),
        patch_revision: Some(3),
        hunks: vec![
            StagedHunk {
                change: LineChange {
                    original: 1..1,
                    modified: 1..2,
                },
                rows: PatchRow(3)..=PatchRow(3),
            },
            StagedHunk {
                change: LineChange {
                    original: 2..5,
                    modified: 3..5,
                },
                rows: PatchRow(5)..=PatchRow(9),
            },
        ],
    };

    let pane = DocumentPane {
        buffer_id: 9,
        view_id: 2,
    };
    let mut unstaged = Editor::comparison(
        pane,
        GitComparison::Unstaged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: IndexSnapshot {
                staged: None,
                index: serde_json::from_value(serde_json::json!({
                    "index": "/repo/.git/index",
                    "path": "note.txt",
                    "entry": { "mode": "100644", "oid": "abcd" },
                }))
                .unwrap(),
                text: index.into(),
            },
        },
    );
    documents.open(pane.buffer_id);
    documents.requests();
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        path: None,
        text: live.into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let section = loop {
        unstaged.poll_section(&documents);
        if unstaged.section_layout_ready(&documents)
            && let Some(section) =
                CombinedSection::update(|| None, Some(&staged), &unstaged, &documents, false)
        {
            break section;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    };

    (section, staged, unstaged, documents)
}

#[test]
fn a_combined_hunk_changes_only_the_visible_lines_of_a_larger_index_replacement() {
    for (head, index, current, staged_text, unstaged_text) in [
        ("a\nb\n", "A\nB\n", "x\nb\n", "x\nB\n", "a\nB\n"),
        ("", "x\ny\nz\n", "m\nz\n", "m\nz\n", ""),
        ("", "x\ny\n", "m\n", "m\n", "x\ny\n"),
        ("a\n", "x\ny\n", "m\n", "m\n", "x\ny\n"),
    ] {
        let visible = compare_lines(head, current);
        let comparison = |before, after| {
            let (mut editor, documents) = staged_comparison(before, after);
            editor.published.section_diff = Some(Rc::new(section_diff::SectionDiff::new(
                &editor.published.index,
                documents.text(editor.pane.buffer_id).unwrap(),
                &editor.published.changes,
                false,
            )));
            editor.published
        };
        let staged = comparison(head, index);
        let unstaged = comparison(index, current);
        let selected = DiffSelection::current(SelectedLines::Cursor(0)).on_index(
            visible.iter(),
            &staged,
            &unstaged,
        );
        assert_eq!(
            zess_git::stage_changes(index, current, &selected.unstaged).unwrap(),
            staged_text
        );
        if unstaged_text == index {
            assert!(!selected.can_unstage());
            continue;
        }
        let revert = selected
            .staged
            .iter()
            .map(|change| LineChange {
                original: change.modified.clone(),
                modified: change.original.clone(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            zess_git::stage_changes(index, head, &revert).unwrap(),
            unstaged_text
        );
    }
}

#[test]
fn restoring_disjoint_deletions_preserves_line_boundaries_when_either_side_lacks_a_final_newline() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    for (index, current, changes, expected) in [
        (
            "a\nb",
            "x\n",
            vec![LineChange {
                original: 1..2,
                modified: 0..0,
            }],
            "b\nx\n",
        ),
        (
            "a\nb\nc\nd",
            "a",
            vec![
                LineChange {
                    original: 1..2,
                    modified: 1..1,
                },
                LineChange {
                    original: 3..4,
                    modified: 1..1,
                },
            ],
            "a\nb\nd",
        ),
    ] {
        let mut documents = Documents::default();
        documents.open(pane.buffer_id);
        documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
            buffer_id: pane.buffer_id,
            version: 1,
            modified: false,
            readonly: false,
            language: None,
            path: None,
            text: current.into(),
            history: zess_protocol::document::DocumentHistory::default(),
        }));
        restore_worktree_changes(pane, &mut documents, index, &changes).unwrap();
        assert_eq!(documents.text(pane.buffer_id).unwrap().text(), expected);
    }
}

#[test]
fn an_unstaged_insertion_separates_two_project_hunks_within_one_staged_replacement() {
    use zess_protocol::resource::ProjectChange;

    let head = "prefix\nsep\nold one\nbridge\nold two\nend\ntail\n";
    let index = "prefix\nextra\nsep\nnew one\nnew two\nend\ntail\n";
    let live = "prefix\nsep\nnew one\nbridge\nnew two\nend\nother edit\n";
    let (section, staged, unstaged, mut documents) =
        project_with_intervening_insertion(head, index, live);

    // A single character selected on either side maps to the corresponding
    // new text line in the Index. The earlier deletion shifts Index coordinates.
    for (source, offset, original, modified) in [
        (
            SectionSource::Baseline,
            head.find("old one").unwrap(),
            2..3,
            3..4,
        ),
        (
            SectionSource::Current,
            live.find("new two").unwrap(),
            4..5,
            4..5,
        ),
    ] {
        let selection = SectionSelection::Source {
            source,
            range: offset..offset + 1,
        };
        let selected = section
            .editor
            .project_selection(&documents, Some(&selection), Some((&staged, &unstaged)))
            .unwrap();
        let ProjectChange::Unstage { ranges, .. } = selected.unstage(&staged, &documents).unwrap()
        else {
            panic!("neither primary hunk covers the full staged replacement");
        };
        assert_eq!(ranges, [LineChange { original, modified }]);
    }

    let selection = SectionSelection::Source {
        source: SectionSource::Current,
        range: live.find("new one").unwrap()..live.find("end").unwrap(),
    };
    let selected = section
        .editor
        .project_selection(&documents, Some(&selection), Some((&staged, &unstaged)))
        .unwrap();
    let ProjectChange::Unstage { ranges, .. } = selected.unstage(&staged, &documents).unwrap()
    else {
        panic!("the modified side does not select the deleted bridge");
    };
    assert_eq!(
        ranges,
        [
            LineChange {
                original: 2..3,
                modified: 3..4
            },
            LineChange {
                original: 4..5,
                modified: 4..5
            },
        ]
    );

    selected.stage(&unstaged, &mut documents).unwrap();
    let requests = documents.requests();
    let [DocumentRequest::Stage { request, .. }] = requests.as_slice() else {
        panic!("the shared insertion should produce one staging request");
    };
    assert_eq!(
        zess_git::stage_changes(index, live, &request.changes).unwrap(),
        "prefix\nextra\nsep\nnew one\nbridge\nnew two\nend\ntail\n"
    );
}

#[test]
fn a_single_file_diff_keeps_the_last_complete_view_while_a_line_is_removed() {
    for layout in [Layout::Unified, Layout::Split] {
        let (mut editor, mut documents) = unstaged_diff_with_matching_context();
        editor.layout = layout;
        let pane = editor.pane;
        let render = |editor: &mut Editor, documents: &mut Documents| {
            let area = PreviewArea {
                x: 0,
                y: 0,
                width: 82,
                height: 12,
            };
            let mut frame = Frame {
                width: 82,
                height: 12,
                rows: vec![FrameRow::default(); area.height],
                ..Frame::default()
            };
            editor.render(&mut frame, area, true, documents, "", None);
            frame
        };
        let before = render(&mut editor, &mut documents);
        documents
            .edit(pane.buffer_id, pane.view_id, |text| {
                text.replace_line_range(pane.view_id, 27..28, String::new())
            })
            .unwrap();
        let waiting = render(&mut editor, &mut documents);
        assert_eq!(waiting.rows[..11], before.rows[..11]);
        assert_eq!(waiting.cursor, before.cursor);
        assert!(editor.move_hunk(HunkMotion::First, &mut documents).is_err());
        assert!(editor.stage_hunk(&mut documents).is_err());
    }
}

#[test]
fn scrolling_a_retained_split_comparison_survives_publication() {
    let (mut editor, mut documents) = unstaged_diff_with_matching_context();
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 82,
        height: 25,
    };
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 06",
        SectionSource::Current,
    );
    let pane = editor.pane;
    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 27..28, String::new())
        })
        .unwrap();
    let area = PreviewArea { height: 12, ..area };
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 19",
        SectionSource::Current,
    );
    scroll_over_split_pane(&mut editor, &mut documents, area.split_preview().1);
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 20",
        SectionSource::Current,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !editor.section_layout_ready(&documents) {
        assert!(std::time::Instant::now() < deadline);
        editor.poll_comparison(&documents);
        std::thread::yield_now();
    }
    assert_split_origin_and_focus(
        &mut editor,
        &mut documents,
        area,
        "context 20",
        SectionSource::Current,
    );
}
