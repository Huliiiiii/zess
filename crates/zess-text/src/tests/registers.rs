use super::*;

#[test]
fn clipboard_copy_preserves_selection_order_and_newlines_in_readonly_buffers() {
    let mut buffer = TextBuffer::new("中文\n甲乙--末尾");
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 3), Range::new(7, 9)]),
        1,
    );
    buffer.set_readonly(true);
    buffer
        .registers
        .values
        .lock()
        .unwrap()
        .insert('"', vec!["原有".into()]);
    let selection = buffer.views[&1].selection.clone();
    let version = buffer.version();

    let effect = buffer.execute_command(1, "yank-to-clipboard").unwrap();

    assert_eq!(effect.clipboard.as_deref(), Some("中文\n\n末尾"));
    assert!(!effect.changed);
    assert_eq!(buffer.text(), "中文\n甲乙--末尾");
    assert_eq!(buffer.version(), version);
    assert_eq!(buffer.views[&1].selection.ranges(), selection.ranges());
    assert_eq!(
        buffer.views[&1].selection.primary_index(),
        selection.primary_index()
    );
    assert_eq!(
        buffer.registers.values.lock().unwrap().get(&'"').unwrap(),
        &["原有"]
    );
}

#[test]
fn ordinary_yank_and_edits_keep_using_internal_registers() {
    for command in ["yank", "delete", "change"] {
        let mut buffer = TextBuffer::new("中文");
        buffer.execute_command(1, "select-all").unwrap();

        let effect = buffer.execute_command(1, command).unwrap();

        assert!(effect.clipboard.is_none());
        assert_eq!(
            buffer.registers.values.lock().unwrap().get(&'"').unwrap(),
            &["中文"]
        );
        assert_eq!(buffer.text(), if command == "yank" { "中文" } else { "" });
    }
}

#[test]
fn named_registers_are_shared_across_buffers_and_selected_for_one_command() {
    let registers = Registers::default();
    let mut source = TextBuffer::new("named");
    source.set_registers(registers.clone());
    source.execute_command(1, "select-all").unwrap();
    choose_register(&mut source, "a");
    source.execute_command(1, "yank").unwrap();
    let mut target = TextBuffer::new("X");
    target.set_registers(registers);
    target.execute_command(1, "yank").unwrap();
    choose_register(&mut target, "a");
    target.execute_command(1, "paste-after").unwrap();
    assert_eq!(target.text(), "Xnamed");
    assert_eq!(target.views[&1].selection.ranges(), &[Range::new(1, 6)]);
    target.execute_command(1, "paste-after").unwrap();
    assert_eq!(target.text(), "XnamedX");
    choose_register(&mut target, "a");
    target.execute_command(1, "move-left").unwrap();
    target.execute_command(1, "paste-before").unwrap();
    assert_eq!(target.text(), "XnameXdX");
}

#[test]
fn deleting_to_the_black_hole_preserves_the_default_register() {
    let mut buffer = TextBuffer::new("ab");
    buffer.execute_command(1, "yank").unwrap();
    buffer.execute_command(1, "move-right").unwrap();
    choose_register(&mut buffer, "_");
    buffer.execute_command(1, "delete").unwrap();
    assert_eq!(buffer.text(), "a");
    choose_register(&mut buffer, "_");
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "a");
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "aa");
}

#[test]
fn special_registers_read_current_selection_indices_contents_and_file_path() {
    let mut buffer = TextBuffer::new_with_path("ab cd", Path::new("sample.txt"));
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 2), Range::new(3, 5)]),
        0,
    );
    choose_register(&mut buffer, "#");
    buffer.execute_command(1, "replace-with-yank").unwrap();
    assert_eq!(buffer.text(), "1 2");
    choose_register(&mut buffer, ".");
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "11 22");
    buffer.execute_command(1, "keep-primary").unwrap();
    choose_register(&mut buffer, "%");
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "11sample.txt 22");
    choose_register(&mut buffer, "#");
    assert!(buffer.execute_command(1, "yank").is_err());
    assert_eq!(buffer.text(), "11sample.txt 22");
}

#[test]
fn linewise_paste_inserts_complete_lines_and_selects_the_inserted_text() {
    let registers = Registers::default();
    let mut source = TextBuffer::new("one\ntwo\n");
    source.set_registers(registers.clone());
    source.execute_command(1, "select-lines").unwrap();
    source.execute_command(1, "yank").unwrap();
    let mut target = TextBuffer::new("abc\ndef");
    target.set_registers(registers);
    target.execute_command(1, "move-right").unwrap();
    target.execute_command(1, "count-2").unwrap();
    target.execute_command(1, "paste-after").unwrap();
    assert_eq!(target.text(), "abc\none\none\ndef");
    assert_eq!(target.views[&1].selection.ranges(), &[Range::new(4, 12)]);
}

#[test]
fn searches_use_shared_registers_across_buffers() {
    let registers = Registers::default();
    let mut source = TextBuffer::new("alpha beta");
    source.set_registers(registers.clone());
    source.execute_command(1, "search-forward").unwrap();
    source
        .submit_prompt(1, TextPromptKind::SearchForward, "beta")
        .unwrap();
    let mut target = TextBuffer::new("beta alpha beta");
    target.set_registers(registers);
    target.execute_command(1, "search-next").unwrap();
    assert_eq!(target.views[&1].selection.ranges(), &[Range::new(11, 15)]);
    choose_register(&mut target, "/");
    target.execute_command(1, "paste-before").unwrap();
    assert_eq!(target.text(), "beta alpha betabeta");
}

#[test]
fn changing_without_yanking_preserves_the_default_register() {
    let mut buffer = TextBuffer::new("ab");
    buffer.execute_command(1, "yank").unwrap();
    buffer.execute_command(1, "move-right").unwrap();
    buffer.execute_command(1, "change-without-yank").unwrap();
    assert_eq!(buffer.view(1).mode(), "insert");
    buffer.input_text(1, "c").unwrap();
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "paste-after").unwrap();
    assert_eq!(buffer.text(), "aca");
}

#[test]
fn clipboard_registers_read_and_write_the_requested_selection() {
    let mut buffer = TextBuffer::new("ab");
    choose_register(&mut buffer, "+");
    let effect = buffer.execute_command(1, "yank").unwrap();
    assert_eq!(effect.clipboard.as_deref(), Some("a"));
    choose_register(&mut buffer, "+");
    let request = buffer
        .execute_command(1, "paste-after")
        .unwrap()
        .clipboard_read
        .unwrap();
    assert_eq!(request.register, '+');
    buffer
        .complete_clipboard_read(1, request, "X".into())
        .unwrap();
    assert_eq!(buffer.text(), "aXb");
    choose_register(&mut buffer, "*");
    let effect = buffer.execute_command(1, "yank").unwrap();
    assert_eq!(effect.primary_clipboard.as_deref(), Some("X"));
    choose_register(&mut buffer, "*");
    let request = buffer
        .execute_command(1, "paste-after")
        .unwrap()
        .clipboard_read
        .unwrap();
    assert_eq!(request.register, '*');
    buffer
        .complete_clipboard_read(1, request, "Y".into())
        .unwrap();
    assert_eq!(buffer.text(), "aXYb");
}

#[test]
fn cancelling_register_selection_discards_the_count_and_keeps_select_mode() {
    let mut buffer = TextBuffer::new("abcd");
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.execute_command(1, "count-2").unwrap();
    buffer.execute_command(1, "select-register").unwrap();
    buffer.input_text(1, "Esc").unwrap();
    assert_eq!(buffer.view(1).mode(), "select");
    assert!(!buffer.has_pending_input(1));
    buffer.execute_command(1, "move-right").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 2)]);
}

#[test]
fn selected_registers_remain_visible_until_used_or_cleared() {
    let mut buffer = TextBuffer::new("alpha");
    choose_register(&mut buffer, "a");
    assert_eq!(buffer.pending_input(1), "Register \"a");
    buffer.execute_command(1, "yank").unwrap();
    assert!(buffer.pending_input(1).is_empty());
    choose_register(&mut buffer, "a");
    buffer.execute_command(1, "escape").unwrap();
    assert!(buffer.pending_input(1).is_empty());
}
