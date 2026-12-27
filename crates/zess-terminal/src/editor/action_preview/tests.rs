use zess_protocol::CodeActionPreviewFile;

use super::*;

#[test]
fn paging_a_change_keeps_blank_lines_wide_glyphs_and_line_endings_visible() {
    let mut preview = ActionPreview::new(
        "fix".into(),
        "s".into(),
        CodeActionPreview {
            command: None,
            files: vec![CodeActionPreviewFile {
                path: "a".into(),
                modified_before_edit: false,
                changes: vec![CodeActionChange {
                    id: CodeActionChangeId(0),
                    original_line: 0,
                    modified_line: 0,
                    context_before: String::new(),
                    removed: "old\r\n".into(),
                    added: "\nabcdefghijklmnopqrstuvwx漢end".into(),
                    context_after: String::new(),
                }],
            }],
        },
    );
    let mut frame = Frame {
        width: 32,
        height: 5,
        ..Frame::default()
    };
    let rows = |frame: &Frame| {
        frame
            .rows
            .iter()
            .map(|row| {
                let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
                text.trim().to_owned()
            })
            .collect::<Vec<_>>()
    };

    preview.render(&mut frame, "");
    let first = rows(&frame);
    assert!(first.ends_with(&["1 - old ␍".into(), "1 +".into()]));

    preview.scroll_page(true, frame.width, frame.height);
    preview.render(&mut frame, "");
    assert!(rows(&frame).ends_with(&[
        "2 + abcdefghijklmnopqrstuvwx".into(),
        "+ 漢end [no newline]".into()
    ]));

    preview.scroll_page(false, frame.width, frame.height);
    preview.render(&mut frame, "");
    assert_eq!(rows(&frame), first);
}
