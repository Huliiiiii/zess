use super::*;

#[test]
fn backspace_at_the_start_of_a_document_preserves_its_version() {
    let mut buffer = TextBuffer::new("text");
    buffer.execute_command(1, "insert").unwrap();
    let version = buffer.version();
    let effect = buffer.execute_command(1, "delete-backward").unwrap();
    assert!(!effect.changed);
    assert_eq!(buffer.version(), version);
    assert_eq!(buffer.text(), "text");
}

#[test]
fn repeating_insert_replays_text_deletion_newlines_tabs_and_cursor_movement() {
    let history = InsertHistory::default();
    let mut source = TextBuffer::new("");
    source.set_insert_history(history.clone());
    source.execute_command(1, "insert").unwrap();
    for ch in ["a", "b", "c"] {
        source.input_text(1, ch).unwrap();
    }
    source.execute_command(1, "delete-backward").unwrap();
    source.input_text(1, "X").unwrap();
    source.execute_command(1, "insert-newline").unwrap();
    source.input_text(1, "y").unwrap();
    source.input_text(1, "z").unwrap();
    source.execute_command(1, "move-left").unwrap();
    source.execute_command(1, "delete-backward").unwrap();
    source.input_text(1, "Q").unwrap();
    source.execute_command(1, "insert-tab").unwrap();
    source.execute_command(1, "escape").unwrap();
    assert_eq!(source.text(), "abX\nQ    z");
    let mut target = TextBuffer::new("tail");
    target.set_insert_history(history);
    target.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(target.text(), "abX\nQ    ztail");
    assert_eq!(target.view(1).mode(), "normal");
}

#[test]
fn repeating_insert_replays_typed_and_pasted_text_in_order() {
    let mut buffer = TextBuffer::new("");
    buffer.execute_command(1, "append").unwrap();
    buffer.input_text(1, "A").unwrap();
    buffer.paste_text(1, "b\nβ").unwrap();
    buffer.input_text(1, "C").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    assert_eq!(buffer.text(), "Ab\nβC");

    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "Ab\nβCAb\nβC");
}

#[test]
fn repeated_insertions_preserve_the_original_sequence_and_have_separate_undo_steps() {
    let mut buffer = TextBuffer::new("z");
    buffer.execute_command(1, "append").unwrap();
    buffer.input_text(1, "a").unwrap();
    buffer.input_text(1, "b").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "count-2").unwrap();
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "zababab");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "zabab");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "zab");
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "zabab");
    buffer.execute_command(1, "undo").unwrap();
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "z");
}

#[test]
fn repeating_open_lines_preserves_the_entry_command_and_its_count() {
    let mut buffer = TextBuffer::new("base");
    buffer.execute_command(1, "count-2").unwrap();
    buffer.execute_command(1, "open-below").unwrap();
    buffer.input_text(1, "X").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    assert_eq!(buffer.text(), "base\n\nX");
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "base\n\nX\n\nX");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "base\n\nX");
}

#[test]
fn repeating_change_uses_the_current_selection_and_original_register() {
    let mut buffer = TextBuffer::new("ab");
    choose_register(&mut buffer, "a");
    buffer.execute_command(1, "change").unwrap();
    buffer.input_text(1, "X").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "move-right").unwrap();
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "XX");
    choose_register(&mut buffer, "a");
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "XXb");
}

#[test]
fn unfinished_insertions_and_other_views_do_not_replace_the_completed_history() {
    let history = InsertHistory::default();
    let mut source = TextBuffer::new("");
    source.set_insert_history(history.clone());
    source.execute_command(1, "insert").unwrap();
    source.input_text(1, "A").unwrap();
    source.execute_command(1, "escape").unwrap();
    source.execute_command(1, "append").unwrap();
    source.input_text(1, "B").unwrap();
    source.clone_view(1, 2);
    source.execute_command(2, "escape").unwrap();
    let mut target = TextBuffer::new("");
    target.set_insert_history(history);
    target.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(target.text(), "A");
    assert_eq!(source.text(), "AB");
    assert_eq!(source.view(1).mode(), "insert");
    source.input_text(1, "C").unwrap();
    source.execute_command(1, "escape").unwrap();
    target.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(target.text(), "ABC");
}

#[test]
fn readonly_discards_the_unfinished_insertion_but_preserves_repeat_history() {
    let mut buffer = TextBuffer::new("");
    buffer.execute_command(1, "insert").unwrap();
    buffer.input_text(1, "A").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "append").unwrap();
    buffer.input_text(1, "B").unwrap();
    buffer.set_readonly(true);
    assert_eq!(buffer.text(), "AB");
    assert_eq!(buffer.view(1).mode(), "normal");
    assert!(matches!(
        buffer.views[&1].insert_recording,
        InsertRecording::Idle
    ));

    buffer.set_readonly(false);
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "A");
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "AA");
}

#[test]
fn readonly_discards_unfinished_insertions_in_all_views() {
    let history = InsertHistory::default();
    let mut completed = TextBuffer::new("");
    completed.set_insert_history(history.clone());
    completed.execute_command(1, "insert").unwrap();
    completed.input_text(1, "A").unwrap();
    completed.execute_command(1, "escape").unwrap();

    let mut buffer = TextBuffer::new("");
    buffer.set_insert_history(history);
    buffer.execute_command(1, "insert").unwrap();
    buffer.input_text(1, "B").unwrap();
    buffer.execute_command(2, "insert").unwrap();
    buffer.input_text(2, "C").unwrap();
    buffer.set_readonly(true);
    assert_eq!(buffer.text(), "CB");
    for id in [1, 2] {
        assert_eq!(buffer.view(id).mode(), "normal");
        assert!(matches!(
            buffer.views[&id].insert_recording,
            InsertRecording::Idle
        ));
    }
    buffer.set_readonly(false);
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "B");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "");
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "A");
}

#[test]
fn insertions_in_different_views_have_separate_undo_transactions() {
    let mut buffer = TextBuffer::new("");
    buffer.execute_command(1, "insert").unwrap();
    buffer.input_text(1, "A").unwrap();
    buffer.execute_command(2, "insert").unwrap();
    buffer.input_text(2, "B").unwrap();
    buffer.remove_view(2);
    buffer.input_text(1, "C").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    assert_eq!(buffer.text(), "BAC");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "BA");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "A");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "");
}

#[test]
fn repeat_insert_rejects_reentry_without_corrupting_the_recording() {
    let mut buffer = TextBuffer::new("");
    buffer.execute_command(1, "insert").unwrap();
    buffer.input_text(1, "A").unwrap();
    assert!(buffer.execute_command(1, "repeat-insert").is_err());
    buffer.input_text(1, "B").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "repeat-insert").unwrap();
    assert_eq!(buffer.text(), "AABB");
    buffer.set_readonly(true);
    assert!(!buffer.execute_command(1, "repeat-insert").unwrap().changed);
    assert_eq!(buffer.text(), "AABB");
}

#[test]
fn saving_through_a_symlink_preserves_the_link_and_target_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target.txt");
    let link = directory.path().join("link.txt");
    fs::write(&target, "old").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
    symlink("target.txt", &link).unwrap();
    let mut buffer = TextBuffer::open(&link).unwrap();
    buffer.execute(1, TextCommand::Insert).unwrap();
    buffer.input_event(1, TextInput::Character('!')).unwrap();

    buffer.save(None).unwrap();

    assert_eq!(fs::read_link(link).unwrap(), Path::new("target.txt"));
    assert_eq!(fs::read_to_string(&target).unwrap(), "!old");
    assert_eq!(
        fs::metadata(target).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[cfg(unix)]
#[test]
fn saving_a_retargeted_symlink_leaves_both_targets_untouched() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original.txt");
    let new = directory.path().join("new.txt");
    let link = directory.path().join("link.txt");
    fs::write(&original, "same").unwrap();
    fs::write(&new, "same").unwrap();
    symlink(&original, &link).unwrap();
    let mut buffer = TextBuffer::open(&link).unwrap();
    buffer.execute(1, TextCommand::Insert).unwrap();
    buffer.input_event(1, TextInput::Character('!')).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&new, &link).unwrap();

    let error = buffer.save(None).unwrap_err();
    assert!(format!("{error:#}").contains("file changed on disk"));
    assert_eq!(fs::read_to_string(original).unwrap(), "same");
    assert_eq!(fs::read_to_string(new).unwrap(), "same");
}

#[test]
fn reloading_maps_each_views_selection_through_the_file_changes() {
    let mut buffer = TextBuffer::new("first\nsecond\nthird\n");
    buffer.goto_line(1, 1);
    buffer.goto_line(2, 2);

    buffer.reload_contents("sample.txt".into(), "new\nfirst\nsecond\nthird\n");

    assert_eq!(buffer.view(1).cursor(), (2, 0));
    assert_eq!(buffer.view(2).cursor(), (3, 0));
    assert!(!buffer.modified());
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(buffer.text(), "first\nsecond\nthird\n");
    assert!(buffer.modified());
    buffer.execute(1, TextCommand::Redo).unwrap();
    assert_eq!(buffer.text(), "new\nfirst\nsecond\nthird\n");
    assert!(!buffer.modified());
}

#[test]
fn reloading_a_hidden_buffer_preserves_its_history_without_creating_a_view() {
    let mut buffer = TextBuffer::new("before\n");

    buffer.reload_contents("sample.txt".into(), "after\n");

    assert_eq!(buffer.text(), "after\n");
    assert!(buffer.views.is_empty());
    assert!(!buffer.modified());
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(buffer.text(), "before\n");
}

#[test]
fn undoing_a_manual_reload_restores_the_requesting_views_selection() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("note.txt");
    fs::write(&path, "first\nsecond\nthird\n").unwrap();
    let mut buffer = TextBuffer::open(&path).unwrap();
    buffer.goto_line(1, 1);
    buffer.goto_line(2, 2);
    fs::write(&path, "new\nfirst\nsecond\nthird\n").unwrap();

    buffer.reload(2).unwrap();
    buffer.execute(2, TextCommand::Undo).unwrap();

    assert_eq!(buffer.text(), "first\nsecond\nthird\n");
    assert_eq!(buffer.view(2).cursor(), (2, 0));
}
