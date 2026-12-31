use std::path::Path;

use super::SourceCopyCommand::RelativePathWithLineRange;
use super::*;

#[test]
fn copying_a_long_word_preserves_the_selection_and_stops_at_whitespace() {
    let mut text = TextBuffer::new("x crate::Thing\ty");
    let selection = crate::Selection::single(0, 8);
    text.restore_selection(1, selection.clone());
    let effect = text
        .copy_source(1, SourceCopyCommand::LongWord, None)
        .unwrap();
    assert_eq!(effect.clipboard.as_deref(), Some("crate::Thing"));
    assert_eq!(text.view(1).selection(), &selection);

    text.restore_selection(1, crate::Selection::point(14));
    assert!(
        text.copy_source(1, SourceCopyCommand::LongWord, None)
            .is_err()
    );
}

#[test]
fn copying_a_projected_range_uses_source_lines_beyond_the_quote_limit() {
    let mut text = TextBuffer::new(&format!(
        "skip\n{}\nend\n",
        "x".repeat(SelectedLines::MAX_BYTES)
    ));
    text.ensure_view(1);
    let projected = text.line_to_char(1)..text.line_to_char(3);
    let copy = text.copy_line_range(1, "file", Some(projected)).unwrap();
    assert_eq!(copy.clipboard.as_deref(), Some("file:2-3"));
}

#[test]
fn reversed_selections_expand_to_whole_source_lines() {
    let mut text = TextBuffer::new("skip\r\n\t猫\r\n  β\r\nend");
    let source = SourceRevision::Document {
        path: "src/file".into(),
    };
    let selection = crate::Selection::single(15, 7);
    text.restore_selection(1, selection.clone());
    let copy = text
        .copy_source(1, RelativePathWithLineRange, Some("src/file"))
        .unwrap();
    assert_eq!(copy.clipboard.as_deref(), Some("src/file:2-3"));
    assert_eq!(text.view(1).selection(), &selection);
    assert_eq!(
        text.selected_lines(1, source.clone(), None).unwrap(),
        SelectedLines {
            source: source.clone(),
            start_line: 2,
            end_line: 3,
            code: "\t猫\r\n  β\r\n".into()
        }
    );

    text.restore_selection(1, crate::Selection::point(16));
    let copy = text
        .copy_source(1, RelativePathWithLineRange, Some("src/file"))
        .unwrap();
    assert_eq!(copy.clipboard.as_deref(), Some("src/file:4"));
    assert_eq!(
        text.selected_lines(1, source.clone(), None).unwrap(),
        SelectedLines {
            source,
            start_line: 4,
            end_line: 4,
            code: "end".into()
        }
    );
}

#[test]
fn disjoint_selections_have_no_continuous_source_range() {
    let mut text = TextBuffer::new("first\nskip\nlast");
    let selection = crate::Selection::single(0, 5).push(helix_core::Range::new(11, 15));
    text.restore_selection(1, selection);
    let source = SourceRevision::Document {
        path: "file".into(),
    };
    assert!(text.selected_lines(1, source, None).is_err());
    assert!(
        text.copy_source(1, RelativePathWithLineRange, Some("file"))
            .is_err()
    );
}

#[test]
fn horizontal_clipping_preserves_graphemes_and_the_original_line_ending() {
    let mut text = TextBuffer::new("xy界e\u{301}\r\nlast");
    let mut viewport = PreviewViewport {
        horizontal_scroll: 3,
        ..Default::default()
    };
    let lines = text.surface_source_lines(&mut viewport, 2, 1, false);
    assert_eq!(viewport.horizontal_scroll, 3);
    assert_eq!(lines[0].first_column, 2);
    assert_eq!(lines[0].first_char, 2);
    assert_eq!(lines[0].text, "界e\u{301}\r\n");
    assert!(lines[0].end_of_line);
}

#[test]
fn wrapped_fragments_start_at_the_first_visible_grapheme_and_include_empty_eof() {
    let mut text = TextBuffer::new("a界bcdef\r\n");
    let mut viewport = PreviewViewport {
        scroll: 1,
        ..Default::default()
    };
    let lines = text.surface_source_lines(&mut viewport, 4, 2, true);
    assert_eq!(lines.len(), 2);
    assert_eq!(
        (lines[0].line, lines[0].first_char, lines[0].first_column),
        (0, 3, 4)
    );
    assert_eq!(lines[0].text, "cdef\r\n");
    assert!(lines[0].end_of_line);
    assert_eq!(
        (lines[1].line, lines[1].first_char, lines[1].first_column),
        (1, 9, 0)
    );
    assert_eq!(lines[1].text, "");
    assert!(lines[1].end_of_line);
}

#[test]
fn syntax_highlights_use_document_character_offsets_after_multibyte_text() {
    let mut text = TextBuffer::new_with_path("; 猫\r\ndefine : f x\r\n", Path::new("plugin.w"));
    crate::tests::wait_for_highlight_refresh(&mut text);
    text.goto_line(1, 1);
    let lines = text.view_source_lines(1, 6, 1);
    assert_eq!(
        (lines[0].line, lines[0].first_char, lines[0].text.as_str()),
        (1, 5, "define")
    );
    assert!(!lines[0].end_of_line);
    assert!(lines[0].highlights.contains(&(5..11, "keyword".into())));
}
