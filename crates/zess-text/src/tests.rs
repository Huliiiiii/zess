use super::*;
use std::fs;

mod editable_excerpts;
mod editing;
mod history;
mod inlay;
mod language;
mod navigation;
mod preview;
mod registers;

fn choose_register(buffer: &mut TextBuffer, name: &str) {
    buffer.execute_command(1, "select-register").unwrap();
    buffer.input_text(1, name).unwrap();
}

pub(super) fn rendered_text(result: &RenderResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn styled_text(result: &RenderResult, style: &str) -> String {
    result
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .filter(|span| span.style == style)
        .map(|span| span.text.as_str())
        .collect()
}

pub(super) fn wait_for_highlight_refresh(buffer: &mut TextBuffer) {
    buffer.language.as_mut().unwrap().request();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !buffer.poll_syntax() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
}
