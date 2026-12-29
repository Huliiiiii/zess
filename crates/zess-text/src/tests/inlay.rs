use zess_protocol::{InlayHint, InlayHintKind};

use super::*;

fn hint(position: usize, label: &str) -> InlayHint {
    InlayHint {
        position,
        label: label.into(),
        kind: InlayHintKind::Other,
        padding_left: false,
        padding_right: false,
    }
}

#[test]
fn hint_cells_hit_their_anchor_but_selection_and_copy_only_include_source() {
    let mut buffer = TextBuffer::new("a\t界b");
    buffer.set_inlay_hints(
        1,
        vec![
            hint(2, "🙂"),
            InlayHint {
                kind: InlayHintKind::Parameter,
                padding_left: true,
                ..hint(1, "p")
            },
            InlayHint {
                kind: InlayHintKind::Type,
                padding_right: true,
                ..hint(1, "T")
            },
        ],
    );
    let frame = buffer.render(1, 13, 1, true);
    assert_eq!(rendered_text(&frame), "a pT    🙂界b");
    assert_eq!(styled_text(&frame, "ui.virtual.inlay-hint.parameter"), "p");
    assert_eq!(styled_text(&frame, "ui.virtual.inlay-hint.type"), "T");
    assert_eq!(
        frame.hit_positions[0],
        [0, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3]
    );

    buffer.select_at(1, frame.hit_positions[0][2], false);
    buffer.select_at(1, frame.hit_positions[0][9], true);
    let selected = buffer.render(1, 13, 1, true);
    assert_eq!(selected.cursor, Some((10, 0)));
    assert_eq!(buffer.view(1).cursor(), (0, 2));
    assert_eq!(styled_text(&selected, SELECTION_STYLE), "   界");
    let copied = buffer.execute_command(1, "yank-to-clipboard").unwrap();
    assert_eq!(copied.clipboard.as_deref(), Some("\t界"));
}

#[test]
fn jumps_center_offscreen_and_visible_continuations_with_inlay_hints() {
    let mut buffer = TextBuffer::new("abcdefghijklmnopqrst");
    buffer.set_inlay_hints(1, vec![hint(12, ">>")]);
    buffer.render_wrapped(1, 4, 3, true, "");
    buffer.jump_to_position(1, 14);
    let jumped = buffer.render_wrapped(1, 4, 3, true, "");
    assert_eq!(rendered_text(&jumped), ">>mn\nopqr\nst");
    assert_eq!(jumped.cursor, Some((0, 1)));

    buffer.jump_to_position(1, 12);
    let visible = buffer.render_wrapped(1, 4, 3, true, "");
    assert_eq!(rendered_text(&visible), "ijkl\n>>mn\nopqr");
    assert_eq!(visible.cursor, Some((2, 1)));
}

#[test]
fn wrapped_hints_stay_with_their_source_or_line_ending_when_clipped() {
    let mut buffer = TextBuffer::new("ab界\r\nx");
    buffer.set_inlay_hints(1, vec![hint(2, "1️⃣xy"), hint(3, "end"), hint(6, "end")]);
    buffer.select_at(1, 2, false);
    let frame = buffer.render_wrapped(1, 5, 4, true, ">");
    assert_eq!(rendered_text(&frame), "ab\n>1️⃣界\n>end\nxend");
    assert_eq!(frame.cursor, Some((3, 1)));
    assert_eq!(frame.hit_positions[1], [2; 5]);
    assert_eq!(frame.hit_positions[2], [3; 5]);
    assert_eq!(frame.hit_positions[3], [5, 6, 6, 6, 6]);
    assert_eq!(buffer.visible_lines(1), 0..2);

    buffer.select_at(1, 6, false);
    let narrow = buffer.render_wrapped(1, 2, 5, true, ">");
    assert_eq!(rendered_text(&narrow), "ab\n界\ne\nx\ne");
    assert_eq!(narrow.cursor, Some((1, 4)));
    assert_eq!(narrow.hit_positions[4], [6; 2]);
    let single = buffer.render_wrapped(1, 1, 1, true, "");
    assert_eq!(rendered_text(&single), "");
    assert_eq!(single.cursor, Some((0, 0)));
    assert_eq!(buffer.visible_lines(1), 1..2);
}

#[test]
fn replacing_hints_reflows_a_scrolled_continuation_in_only_its_own_view() {
    let mut buffer = TextBuffer::new("abcdefghij\nnext");
    buffer.render_wrapped(1, 4, 1, true, "");
    buffer.scroll_view(1, 0, 1);
    buffer.set_inlay_hints(1, vec![hint(1, "!!")]);
    let frame = buffer.render_wrapped(1, 4, 1, true, "");
    assert_eq!(rendered_text(&frame), "cdef");
    assert_eq!(frame.hit_positions[0], [2, 3, 4, 5]);
    assert_eq!(buffer.visible_lines(1), 0..1);
    assert_eq!(rendered_text(&buffer.render(2, 10, 1, true)), "abcdefghij");

    buffer.set_text_mode(2, TextMode::Insert).unwrap();
    buffer.input_text(2, "X").unwrap();
    buffer.select_at(1, 0, false);
    assert_eq!(
        rendered_text(&buffer.render_wrapped(1, 4, 1, true, "")),
        "Xabc"
    );
}

#[test]
fn horizontal_scroll_keeps_wide_source_visible_after_a_hint() {
    let mut buffer = TextBuffer::new("ab界");
    buffer.set_inlay_hints(1, vec![hint(2, "🙂xxx")]);
    buffer.select_at(1, 2, false);
    let frame = buffer.render(1, 4, 1, true);
    assert_eq!(rendered_text(&frame), "🙂界");
    assert_eq!(frame.cursor, Some((2, 0)));
    assert_eq!(frame.hit_positions[0], [2; 4]);
    buffer.scroll_view(1, -1, 0);
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "b🙂 ");
    buffer.scroll_view(1, 10, 0);
    buffer.clone_view(1, 3);
    assert_eq!(rendered_text(&buffer.render(3, 4, 1, true)), "ab界");
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "🙂界");
    buffer.set_inlay_hints(1, Vec::new());
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "ab界");
}

#[test]
fn wrapped_hints_leave_room_for_the_next_tab_stop_after_the_indicator() {
    let mut buffer = TextBuffer::new("abcd\tx");
    buffer.set_inlay_hints(1, vec![hint(4, "abc")]);
    buffer.select_at(1, 4, false);
    let frame = buffer.render_wrapped(1, 6, 2, true, ">");
    assert_eq!(rendered_text(&frame), "abcd\n>ab x");
    assert_eq!(frame.cursor, Some((3, 1)));
    assert_eq!(frame.hit_positions[1], [4, 4, 4, 4, 5, 6]);
}

#[test]
fn dropping_hints_corrects_horizontal_scroll_for_followed_and_copied_views() {
    let mut buffer = TextBuffer::new("ab界");
    buffer.select_at(1, 2, false);
    buffer.set_inlay_hints(1, vec![hint(2, "🙂")]);
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "🙂界");
    buffer.clone_view(1, 2);
    assert_eq!(rendered_text(&buffer.render(2, 4, 1, true)), "ab界");
    buffer.set_inlay_hints(1, Vec::new());
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "ab界");
}

#[test]
fn editing_drops_horizontal_scroll_from_hints_on_another_view() {
    let mut buffer = TextBuffer::new("ab界\nx");
    buffer.select_at(1, 2, false);
    buffer.set_inlay_hints(1, vec![hint(2, "🙂")]);
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "🙂界");
    buffer.select_at(2, 4, false);
    buffer.set_text_mode(2, TextMode::Insert).unwrap();
    buffer.input_text(2, "y").unwrap();
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, true)), "ab界");
}

#[test]
fn blank_cells_before_a_wrapped_eof_hint_hit_the_last_source_grapheme_on_the_row() {
    let mut buffer = TextBuffer::new("abc");
    buffer.set_inlay_hints(1, vec![hint(3, "::")]);
    let frame = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(rendered_text(&frame), "abc\n::");
    assert_eq!(frame.hit_positions[0], [0, 1, 2, 2]);
    assert_eq!(frame.hit_positions[1], [3; 4]);
    assert_eq!(
        buffer.render_wrapped(1, 4, 1, true, "").hit_positions[0],
        [0, 1, 2, 2]
    );
}

#[test]
fn following_a_tab_keeps_the_left_edge_when_the_cursor_already_fits() {
    let mut buffer = TextBuffer::new("abcd\t");
    buffer.select_at(1, 4, false);
    let plain = buffer.render(1, 5, 1, true);
    assert_eq!(rendered_text(&plain), "abcd ");
    assert_eq!(plain.cursor, Some((4, 0)));
    buffer.set_inlay_hints(1, vec![hint(1, "xyz")]);
    let projected = buffer.render_projected(1, 5, std::iter::once(0..1).collect(), true, None);
    assert_eq!(rendered_text(&projected), "abcd ");
    assert_eq!(projected.cursor, Some((4, 0)));
}

#[test]
fn jump_back_rechecks_horizontal_scroll_after_hints_disappear() {
    let mut buffer = TextBuffer::new("ab界");
    buffer.set_inlay_hints(1, vec![hint(2, "xxxxx")]);
    buffer.select_at(1, 2, false);
    buffer.render(1, 4, 1, true);
    buffer.scroll_view(1, 0, -1);
    let jump = buffer.track_jump(1);
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();

    buffer.set_inlay_hints(1, Vec::new());
    buffer.render(1, 4, 1, true);
    buffer.restore_jump(1, &jump);
    let restored = buffer.render(1, 4, 1, true);
    assert_eq!(rendered_text(&restored), "ab界");
    assert_eq!(restored.cursor, Some((2, 0)));
}

#[test]
fn refreshing_hints_on_another_line_preserves_the_horizontal_viewport() {
    let mut buffer = TextBuffer::new("abcdefghij\nx");
    buffer.select_at(1, 9, false);
    buffer.render(1, 4, 2, true);
    buffer.select_at(1, 6, false);
    for hints in [vec![], vec![hint(11, "T")], vec![]] {
        buffer.set_inlay_hints(1, hints);
        let frame = buffer.render(1, 4, 2, true);
        assert_eq!(rendered_text(&frame), "ghij\n");
        assert_eq!(frame.cursor, Some((0, 0)));
    }
}
