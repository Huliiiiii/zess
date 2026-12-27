use anyhow::{Context, Result, ensure};
use zess_text::{TextCommand, TextMode, TrackedJump};

use super::{Documents, ProjectEdits, SectionPosition};

#[derive(PartialEq)]
pub(in crate::workbench) struct ProjectEditsJump {
    file: usize,
    source: TrackedJump,
    top: SectionPosition,
    viewport_size: Option<(usize, usize)>,
    reveal_cursor: bool,
}

impl ProjectEdits {
    pub(in crate::workbench) fn jump(&self, documents: &mut Documents) -> Option<ProjectEditsJump> {
        if !self.ready() {
            return None;
        }
        let pane = self.active_document();
        Some(ProjectEditsJump {
            file: self.active,
            source: documents.text_for_view(pane)?.track_jump(pane.view_id),
            top: self.top,
            viewport_size: self.viewport_size,
            reveal_cursor: self.reveal_cursor || self.viewport.cursor_visible,
        })
    }

    pub(in crate::workbench) fn restore_jump(
        &mut self,
        jump: &ProjectEditsJump,
        documents: &mut Documents,
    ) -> bool {
        let Some(file) = self.files.get(jump.file) else {
            return false;
        };
        if !matches!(file.source, super::Source::Loaded(_)) {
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

    pub(in crate::workbench) fn move_boundary(
        &mut self,
        documents: &mut Documents,
        end: bool,
        count: Option<usize>,
    ) -> Result<()> {
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .context("document has not loaded")?;
        text.cancel_pending_command(pane.view_id);
        let extend = text.view(pane.view_id).text_mode() == TextMode::Select;
        let origin = text.view(pane.view_id).cursor().0;
        // As in a full document, an explicit count selects a one-based logical line.
        let mut remaining = count.map_or(if end { usize::MAX } else { 0 }, |n| n.saturating_sub(1));
        let mut target = None;
        'files: for (index, file) in self.files.iter().enumerate() {
            let Some(text) = documents.text(file.pane.buffer_id) else {
                continue;
            };
            for lines in file.excerpts(text) {
                let line = lines.start + remaining.min(lines.len() - 1);
                target = Some((index, line, lines.contains(&origin)));
                if remaining < lines.len() {
                    break 'files;
                }
                remaining -= lines.len();
            }
        }
        let (index, line, local) = target.context("there are no loaded edit locations")?;
        ensure!(
            !extend || (index == self.active && local),
            "selection cannot cross an excerpt boundary"
        );
        let pane = self.files[index].pane;
        let text = documents
            .text_for_view(pane)
            .expect("the target belongs to a loaded document");
        text.select_at(pane.view_id, text.line_to_char(line), extend);
        self.active = index;
        self.reveal();
        Ok(())
    }

    pub(in crate::workbench) fn move_vertical(
        &mut self,
        documents: &mut Documents,
        down: bool,
        count: usize,
    ) -> Result<()> {
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .context("document has not loaded")?;
        let view = text.view(pane.view_id);
        let line = view.cursor().0;
        let column = text.vertical_column(pane.view_id);
        let crosses = view.text_mode() == TextMode::Normal && view.selection_count() == 1;
        let current = self.files[self.active]
            .excerpts(text)
            .into_iter()
            .find(|lines| lines.contains(&line))
            .context("the cursor is outside the project edits")?;
        let edge = if down { current.end - 1 } else { current.start };
        let available = line.abs_diff(edge);
        if count <= available {
            let command = if down {
                TextCommand::MoveDown
            } else {
                TextCommand::MoveUp
            };
            documents.execute(pane.buffer_id, pane.view_id, command)?;
            self.reveal();
            return Ok(());
        }
        let mut target = (self.active, edge);
        let mut remaining = count - available;
        let mut file = self.active;
        while let Some(source) = self.files.get(file) {
            if let Some(text) = documents.text(source.pane.buffer_id) {
                let mut excerpts = source.excerpts(text);
                if !down {
                    excerpts.reverse();
                }
                for lines in excerpts {
                    if file == self.active
                        && (if down {
                            lines.start <= edge
                        } else {
                            lines.end > edge
                        })
                    {
                        continue;
                    }
                    let distance = remaining.min(lines.len());
                    target = (
                        file,
                        if down {
                            lines.start + distance - 1
                        } else {
                            lines.end - distance
                        },
                    );
                    remaining -= distance;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            if remaining == 0 || (!down && file == 0) {
                break;
            }
            file = if down { file + 1 } else { file - 1 };
        }
        let text = documents
            .text_for_view(pane)
            .expect("the active document was loaded");
        text.cancel_pending_command(pane.view_id);
        ensure!(crosses, "selection cannot cross an excerpt boundary");
        self.active = target.0;
        let pane = self.active_document();
        let text = documents
            .text_for_view(pane)
            .expect("the target line belongs to a loaded document");
        text.goto_vertical_line(pane.view_id, target.1, column);
        self.reveal();
        Ok(())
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
            .files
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
        text.select_at(pane.view_id, position, false);
        self.reveal();
        Ok(())
    }
}
