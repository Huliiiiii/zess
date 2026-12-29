use anyhow::{Context, Result, ensure};
use zess_text::{TextMode, TrackedJump};

use super::{Documents, ExcerptView, SectionPosition};

#[derive(PartialEq)]
pub(in crate::workbench) struct ExcerptJump {
    pane: zess_protocol::workspace_view::DocumentPane,
    file: usize,
    source: TrackedJump,
    top: SectionPosition,
    viewport_size: Option<(usize, usize)>,
    reveal_cursor: bool,
}

impl ExcerptView {
    pub(in crate::workbench) fn navigate(
        &mut self,
        documents: &mut Documents,
        motion: zess_text::ExcerptMotion,
        jump: bool,
    ) -> Result<()> {
        use crate::multi_buffer::navigation::{Navigation, Target};
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .context("document has not loaded")?;
        let view = text.view(pane.view_id);
        let selection = view.selection().primary();
        let offset = selection.cursor(text.rope().slice(..));
        let extend = view.text_mode() == TextMode::Select;
        let cursor_row = text.rope().char_to_line(offset);
        let column = motion
            .vertical()
            .then(|| text.vertical_column(pane.view_id));
        let files = self.buffer.documents();
        let target = |range| Target {
            file: self.active,
            source: (),
            range,
        };
        let mut path = if motion.linewise() {
            let start = selection.from();
            let end = text.previous_grapheme_boundary(selection.to());
            Navigation::lines(
                motion,
                (target(zess_text::Range::point(start)), text),
                (target(zess_text::Range::point(end)), text),
                files.len(),
            )
        } else {
            Navigation::new(motion, target(selection), files.len())
        };
        text.cancel_pending_command(pane.view_id);
        loop {
            let file = &files[path.file];
            if let Some(text) = documents.text(file.pane.buffer_id) {
                let mut ranges = file.excerpts(text);
                if path.motion.backward() {
                    ranges.reverse();
                }
                if ranges.into_iter().any(|lines| path.visit((), text, lines)) {
                    break;
                }
            }
            if !path.advance(files.len()) {
                break;
            }
        }
        let Some(target) = path.target else {
            return Ok(());
        };
        let pane = files[target.file].pane;
        let text = documents
            .text_for_view(pane)
            .context("the destination is loading")?;
        if extend || path.motion.linewise() {
            let head = target.range.cursor_line(text.rope().slice(..));
            ensure!(
                target.file == self.active
                    && files[target.file]
                        .excerpts(text)
                        .iter()
                        .any(|lines| lines.contains(&cursor_row) && lines.contains(&head)),
                "selection cannot cross an excerpt boundary"
            );
        }
        if let Some(anchor) = path.line_anchor {
            let (from, to) = if path.motion.backward() {
                (anchor.range.head, target.range.anchor)
            } else {
                (anchor.range.anchor, target.range.head)
            };
            text.restore_selection(pane.view_id, zess_text::Selection::single(from, to));
        } else if let Some(column) = column {
            let row = text.rope().char_to_line(target.range.head);
            text.goto_vertical_line(pane.view_id, row, column);
        } else if extend && !path.motion.searching() {
            text.select_at(
                pane.view_id,
                target.range.cursor(text.rope().slice(..)),
                true,
            );
        } else {
            text.restore_selection(pane.view_id, target.range.into());
        }
        if jump {
            text.reveal_jump(pane.view_id);
        }
        self.active = target.file;
        self.reveal();
        Ok(())
    }

    pub(in crate::workbench) fn jump(&self, documents: &mut Documents) -> Option<ExcerptJump> {
        if !self.ready() {
            return None;
        }
        let pane = self.active_document();
        Some(ExcerptJump {
            pane,
            file: self.active,
            source: documents.text_for_view(pane)?.track_jump(pane.view_id),
            top: self.top,
            viewport_size: self.viewport_size,
            reveal_cursor: self.reveal_cursor || self.viewport.cursor_visible,
        })
    }

    pub(in crate::workbench) fn restore_jump(
        &mut self,
        jump: &ExcerptJump,
        documents: &mut Documents,
    ) -> bool {
        let Some(file) = self.buffer.documents().get(jump.file) else {
            return false;
        };
        if file.pane != jump.pane || !matches!(file.source, super::Source::Loaded(_)) {
            return false;
        }
        let pane = file.pane;
        let Some(text) = documents.text_for_view(pane) else {
            return false;
        };
        text.restore_jump(pane.view_id, &jump.source);
        self.active = jump.file;
        self.top = jump.top;
        self.viewport_size = jump.viewport_size;
        self.reveal_cursor = jump.reveal_cursor;
        true
    }

    pub(in crate::workbench) fn move_change(
        &mut self,
        documents: &mut Documents,
        next: bool,
        count: usize,
    ) -> Result<()> {
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .context("document has not loaded")?;
        text.cancel_pending_command(pane.view_id);
        let cursor = text
            .view(pane.view_id)
            .selection()
            .primary()
            .cursor(text.rope().slice(..));
        let current = (self.active, cursor);
        let changes = self
            .buffer
            .documents()
            .iter()
            .enumerate()
            .flat_map(|(index, file)| file.ranges().map(move |range| (index, range.start)));
        let target = if next {
            changes
                .filter(|position| *position > current)
                .nth(count.saturating_sub(1))
        } else {
            changes
                .rev()
                .filter(|position| *position < current)
                .nth(count.saturating_sub(1))
        };
        let Some((file, position)) = target else {
            return Ok(());
        };
        self.active = file;
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .context("document has not loaded")?;
        text.jump_to_position(pane.view_id, position);
        self.reveal();
        Ok(())
    }
}
