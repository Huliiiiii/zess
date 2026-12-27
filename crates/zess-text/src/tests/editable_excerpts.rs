use super::*;

#[test]
fn changing_the_last_line_preserves_the_boundary_register_and_history() {
    let mut buffer = TextBuffer::new("a\r\nhidden\r\nb");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.execute(1, TextCommand::Yank).unwrap();
    buffer.execute(1, TextCommand::SelectMode).unwrap();
    buffer.execute(1, TextCommand::SelectLines).unwrap();
    buffer.track_changes();

    assert!(buffer.execute(1, TextCommand::Change).is_err());

    assert_eq!(buffer.text(), "a\r\nhidden\r\nb");
    assert_eq!(buffer.view(1).mode(), "select");
    assert_eq!(buffer.view(1).selection(), &Selection::single(0, 3));
    assert_eq!(buffer.read_register(1, '"').unwrap(), ["a"]);
    assert_eq!(buffer.history_revision(), 0);
    assert!(!buffer.has_pending_history());
    assert!(buffer.take_document_steps().is_empty());
}

#[test]
fn a_single_out_of_bounds_change_rejects_all_cursors() {
    let mut buffer = TextBuffer::new("ab\r\nhidden\r\nx\r\ntail");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.restore_selection(
        1,
        [Range::new(0, 1), Range::new(12, 13)].into_iter().collect(),
    );
    buffer.execute(1, TextCommand::Append).unwrap();
    buffer.track_changes();
    assert!(buffer.execute(1, TextCommand::DeleteForward).is_err());
    assert_eq!(buffer.text(), "ab\r\nhidden\r\nx\r\ntail");
    assert!(buffer.take_document_steps().is_empty());

    buffer.input_text(1, "甲").unwrap();
    buffer.input_text(1, "乙").unwrap();
    buffer.execute(1, TextCommand::Escape).unwrap();
    assert_eq!(buffer.text(), "a甲乙b\r\nhidden\r\nx甲乙\r\ntail");
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(buffer.text(), "ab\r\nhidden\r\nx\r\ntail");
    buffer.execute(1, TextCommand::Redo).unwrap();
    assert_eq!(buffer.text(), "a甲乙b\r\nhidden\r\nx甲乙\r\ntail");
}

#[test]
fn rejected_backspace_is_excluded_from_repeat_insert() {
    let mut buffer = TextBuffer::new("a\nhidden\nb");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.select_at(1, 9, false);
    buffer.execute(1, TextCommand::Insert).unwrap();
    assert!(buffer.execute(1, TextCommand::DeleteBackward).is_err());
    buffer.input_text(1, "X").unwrap();
    buffer.execute(1, TextCommand::Escape).unwrap();
    buffer.select_at(1, 10, false);
    buffer.execute(1, TextCommand::RepeatInsert).unwrap();
    assert_eq!(buffer.text(), "a\nhidden\nXXb");
}

#[test]
fn linewise_paste_and_join_cannot_reach_the_hidden_next_line() {
    let mut buffer = TextBuffer::new("a\nhidden\nb");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.track_changes();
    assert!(buffer.execute(1, TextCommand::Join).is_err());
    assert!(buffer.paste_text(1, "X\n").is_err());

    choose_register(&mut buffer, "+");
    let read = buffer
        .execute(1, TextCommand::PasteAfter)
        .unwrap()
        .clipboard_read
        .unwrap();
    assert!(
        buffer
            .complete_clipboard_read(1, read, "X\n".into())
            .is_err()
    );
    assert!(buffer.read_register(1, '+').is_none());
    assert_eq!(buffer.text(), "a\nhidden\nb");
    assert!(buffer.take_document_steps().is_empty());
}

#[test]
fn counted_undo_checks_hidden_changes_before_applying_visible_changes() {
    let mut buffer = TextBuffer::new("a\nhidden\nb");
    buffer.set_editable_excerpts(1, &[]);
    assert!(buffer.execute(1, TextCommand::Delete).is_err());
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.select_at(2, 2, false);
    buffer.execute(2, TextCommand::Uppercase).unwrap();
    buffer.execute(1, TextCommand::Uppercase).unwrap();
    buffer.track_changes();
    buffer.push_command_count(1, 2);
    assert!(buffer.execute(1, TextCommand::Undo).is_err());
    assert_eq!(buffer.text(), "A\nHidden\nb");
    assert_eq!(buffer.history_revision(), 2);
    assert!(buffer.take_document_steps().is_empty());
    buffer.execute(1, TextCommand::Undo).unwrap();
    buffer.execute(2, TextCommand::Undo).unwrap();
    assert!(buffer.execute(1, TextCommand::Redo).is_err());
    buffer.clear_editable_excerpts(1);
    buffer.execute(1, TextCommand::Redo).unwrap();
    assert_eq!(buffer.text(), "a\nHidden\nb");
}

#[test]
fn counted_undo_cannot_split_a_project_transaction() {
    let mut buffer = TextBuffer::new("a\nhidden\nb");
    let transaction = Transaction::change(buffer.rope(), std::iter::once((0, 1, Some("A".into()))));
    let id = zess_protocol::ProjectTransactionId(5);
    buffer.commit_project_transaction(id, transaction);
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.execute(1, TextCommand::Lowercase).unwrap();
    let direction = zess_protocol::ProjectHistoryDirection::Undo;
    assert_eq!(
        buffer.excerpt_history_plan(1, direction, 1).unwrap(),
        (1, None)
    );
    assert_eq!(
        buffer.excerpt_history_plan(1, direction, 2).unwrap(),
        (1, Some(id))
    );
    buffer.push_command_count(1, 2);
    assert!(buffer.execute(1, TextCommand::Undo).is_err());
    assert_eq!(buffer.text(), "a\nhidden\nb");
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(
        buffer.next_project_transaction(zess_protocol::ProjectHistoryDirection::Undo),
        Some(id)
    );
}

#[test]
fn history_planning_reports_only_the_first_project_in_each_direction() {
    use zess_protocol::{ProjectHistoryDirection, ProjectTransactionId};

    let mut buffer = TextBuffer::new("a\nhidden\nb");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    for (id, value) in [(42, "A"), (43, "B")] {
        let transaction =
            Transaction::change(buffer.rope(), std::iter::once((0, 1, Some(value.into()))));
        buffer.commit_project_transaction(ProjectTransactionId(id), transaction);
    }
    let undo = ProjectHistoryDirection::Undo;
    let redo = ProjectHistoryDirection::Redo;
    assert_eq!(
        buffer.excerpt_history_plan(1, undo, 2).unwrap(),
        (0, Some(ProjectTransactionId(43)))
    );
    buffer.execute(2, TextCommand::Undo).unwrap();
    assert_eq!(
        buffer.excerpt_history_plan(1, undo, 2).unwrap(),
        (0, Some(ProjectTransactionId(42)))
    );
    assert_eq!(
        buffer.excerpt_history_plan(1, redo, 2).unwrap(),
        (0, Some(ProjectTransactionId(43)))
    );
    assert!(buffer.execute(1, TextCommand::Redo).is_err());
    assert_eq!(buffer.text(), "A\nhidden\nb");
}

#[test]
fn select_all_copies_only_visible_text_and_cannot_merge_across_hidden_lines() {
    let mut buffer = TextBuffer::new("first\nsecret\nlast");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    assert!(buffer.execute(1, TextCommand::MergeSelections).is_err());
    assert_eq!(
        buffer.view(1).selection().ranges(),
        &[Range::new(0, 5), Range::new(13, 17)]
    );
    let copy = buffer.execute(1, TextCommand::YankToClipboard).unwrap();
    assert_eq!(copy.clipboard.as_deref(), Some("first\nlast"));
    buffer.execute(1, TextCommand::Yank).unwrap();
    assert_eq!(buffer.read_register(1, '"').unwrap(), ["first", "last"]);
    buffer.execute(1, TextCommand::Uppercase).unwrap();
    assert_eq!(buffer.text(), "FIRST\nsecret\nLAST");
}

#[test]
fn hidden_lines_are_skipped_by_search_and_cannot_be_selected_by_a_script() {
    let mut buffer = TextBuffer::new("hidden\na\nhidden target\ntarget\nhidden");
    buffer.set_editable_excerpts(1, &[1..2, 3..4]);
    buffer.execute(1, TextCommand::GotoFileEnd).unwrap();
    assert_eq!(buffer.view(1).cursor(), (3, 0));
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();
    assert_eq!(buffer.view(1).cursor(), (1, 0));
    buffer.goto_line(1, 2);
    buffer.select_at(1, 0, false);
    buffer.restore_selection(1, Selection::single(0, 13));
    assert_eq!(buffer.view(1).cursor(), (1, 0));
    buffer.execute(1, TextCommand::SearchForward).unwrap();
    buffer
        .submit_prompt(1, TextPromptKind::SearchForward, "target")
        .unwrap();
    assert_eq!(buffer.view(1).cursor(), (3, 5));
    buffer.execute(1, TextCommand::SearchBackward).unwrap();
    buffer
        .submit_prompt(1, TextPromptKind::SearchBackward, "hidden")
        .unwrap();
    assert_eq!(buffer.view(1).cursor(), (3, 5));
    buffer.set_editable_excerpts(1, &[]);
    assert!(buffer.execute(1, TextCommand::YankToClipboard).is_err());
    assert!(
        buffer
            .copy_source(1, SourceCopyCommand::SymbolName, None)
            .is_err()
    );
}

#[test]
fn excerpt_lines_follow_inserted_newlines_and_include_the_final_empty_line() {
    let mut buffer = TextBuffer::new("a\r\nhidden\r\nb\r\n");
    buffer.set_editable_excerpts(1, &[0..1, 2..4]);
    buffer.execute(1, TextCommand::Append).unwrap();
    buffer.execute(1, TextCommand::InsertNewline).unwrap();
    buffer.input_text(1, "x").unwrap();
    assert_eq!(buffer.editable_excerpt_lines(1).unwrap(), [0..2, 3..5]);
    buffer.execute(1, TextCommand::Escape).unwrap();
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(buffer.editable_excerpt_lines(1).unwrap(), [0..1, 2..4]);
}

#[test]
fn changing_excerpts_invalidates_a_pending_clipboard_paste() {
    let mut buffer = TextBuffer::new("one\nsecret\ntwo");
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    choose_register(&mut buffer, "+");
    let read = buffer
        .execute(1, TextCommand::PasteBefore)
        .unwrap()
        .clipboard_read
        .unwrap();
    buffer.set_editable_excerpts(1, &[]);
    buffer.set_editable_excerpts(1, &[0..1, 2..3]);
    assert!(buffer.complete_clipboard_read(1, read, "X".into()).is_err());
    assert_eq!(buffer.text(), "one\nsecret\ntwo");
}
