use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_plugin::{ConfirmationAction, ConfirmationKeys, command_menu::render_key_hints};
use zess_ui::{Frame, FrameRow, Span};

use crate::{TerminalIo, clip_to_width, encode_key, sanitize};

pub(super) fn drain_confirmation_input(terminal: &mut impl TerminalIo) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    while let Some(event) = terminal.poll_event(Duration::ZERO)? {
        if matches!(
            event,
            Event::Resize(..) | Event::FocusGained | Event::FocusLost
        ) {
            events.push(event);
        }
    }
    Ok(events)
}

pub(super) fn confirmation_key(key: KeyEvent) -> Option<String> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    // encode_key drops modifiers on named keys. Never turn e.g. Ctrl-Enter into Enter.
    let supported = match key.code {
        KeyCode::Char(_) => KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
        KeyCode::BackTab => KeyModifiers::SHIFT,
        _ => KeyModifiers::NONE,
    };
    if !supported.contains(key.modifiers) {
        return None;
    }
    encode_key(key)
}

pub(super) fn confirmation_action(
    keys: &ConfirmationKeys,
    key: KeyEvent,
) -> Option<ConfirmationAction> {
    keys.action(&confirmation_key(key)?)
}

pub(super) fn render_confirmation(
    frame: &mut Frame,
    keys: &ConfirmationKeys,
    question: &str,
    warning: Option<&str>,
) -> String {
    frame.cursor = None;
    frame.prompt.clear();
    let width = usize::from(frame.width);
    let question = sanitize(question);
    let warning = warning.map(sanitize);
    let choices = keys.choices();
    let [(confirm, submit), (cancel, abort)] = &choices;
    let hints = format!("{confirm} {submit}  {cancel} {abort}");
    let mut inline = format!("{question}  {hints}");
    if let Some(warning) = &warning {
        inline.push_str("  ");
        inline.push_str(warning);
    }
    if width == 0 || inline.width() <= width {
        return inline;
    }

    let height = usize::from(frame.height.saturating_sub(1));
    frame.rows.resize_with(height, FrameRow::default);
    // The key popup caps its title at 62 cells and key labels at 20.
    let key_width = confirm.width().max(cancel.width());
    if let Some(warning) = &warning
        && warning.width() <= width
        && question.width() + 2 <= width.min(64)
        && key_width <= 20
        && key_width + submit.width().max(abort.width()) + 4 <= width
        && height >= choices.len() + 2
        && render_key_hints(&mut frame.rows, width, &question, &choices)
    {
        return warning.to_string();
    }

    let mut lines = Vec::new();
    wrap(&mut lines, &question, width);
    let question_lines = lines.len();
    if let Some(warning) = warning {
        wrap(&mut lines, &warning, width);
    }
    if hints.width() <= width {
        lines.push(hints);
    } else {
        for (key, action) in choices {
            wrap(&mut lines, &format!("{key} {action}"), width);
        }
    }
    let footer = lines.pop().expect("a confirmation always has two choices");
    if lines.len() > height && question_lines > 1 {
        // A long path may exceed the entire terminal. Keep the action and mark the omission.
        let omitted = (lines.len() - height).min(question_lines - 1);
        lines.drain(1..=omitted);
        let first = clip_to_width(&lines[0], width - 1).0;
        lines[0] = format!("{first}…");
    }
    for (row, text) in frame.rows.iter_mut().rev().zip(lines.into_iter().rev()) {
        row.spans = vec![Span {
            base_style: None,
            style: "status".into(),
            text,
        }];
    }
    footer
}

fn wrap(lines: &mut Vec<String>, text: &str, width: usize) {
    let mut line = String::new();
    let mut columns = 0;
    for grapheme in text.graphemes(true) {
        let size = grapheme.width();
        if columns + size > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            columns = 0;
        }
        if size > width {
            lines.push("�".into());
        } else {
            line.push_str(grapheme);
            columns += size;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
}
