use std::path::Path;

use super::*;

#[test]
fn review_quotes_expand_a_reversed_selection_to_whole_source_lines() {
    let mut text = TextBuffer::new("skip\r\n\t猫\r\n  β\r\nend");
    let source = ReviewSource::Document {
        path: "src/file".into(),
    };
    text.restore_selection(1, crate::Selection::single(15, 7));
    assert_eq!(
        text.review_quote(1, source.clone(), None).unwrap(),
        ReviewQuote {
            source: source.clone(),
            start_line: 2,
            end_line: 3,
            code: "\t猫\r\n  β\r\n".into()
        }
    );

    text.restore_selection(1, crate::Selection::point(16));
    assert_eq!(
        text.review_quote(1, source.clone(), None).unwrap(),
        ReviewQuote {
            source,
            start_line: 4,
            end_line: 4,
            code: "end".into()
        }
    );
}

#[test]
fn review_quotes_reject_disjoint_selections_instead_of_quoting_the_gap() {
    let mut text = TextBuffer::new("first\nskip\nlast");
    let selection = crate::Selection::single(0, 5).push(helix_core::Range::new(11, 15));
    text.restore_selection(1, selection);
    let source = ReviewSource::Document {
        path: "file".into(),
    };
    assert!(text.review_quote(1, source, None).is_err());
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
