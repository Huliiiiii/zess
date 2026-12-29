use crate::multi_buffer::navigation::{Navigation, Target as MotionTarget};
use zess_text::{ExcerptMotion, TextMode};

use super::*;

pub(super) struct PendingMotion {
    pub(super) path: Navigation<SectionSource>,
    side: Option<SectionSource>,
    mode: TextMode,
    anchor: Option<SelectionAnchor>,
    register: Option<char>,
    jump: bool,
    origin: Option<JumpLocation>,
    column: Option<u32>,
}

impl PendingMotion {
    pub(super) const fn is_selecting(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn selection_mode(&self) -> Option<&str> {
        self.is_selecting().then(|| self.mode.as_str())
    }
}

impl ProjectDiff {
    pub(in crate::workbench::git) fn ensure_motion_ready(&self) -> Result<()> {
        ensure!(
            !self
                .navigation
                .as_ref()
                .is_some_and(PendingMotion::is_selecting),
            "wait for the selected Git comparison to finish"
        );
        Ok(())
    }

    fn motion_point<'a>(
        &'a self,
        point: SelectionPoint,
        documents: &'a Documents,
    ) -> Result<(MotionTarget<SectionSource>, &'a zess_text::TextBuffer)> {
        let (_, text) = self.selection_source(point.file, point.source, documents)?;
        Ok((
            MotionTarget {
                file: point.file,
                source: point.source,
                range: zess_text::Range::point(point.offset),
            },
            text,
        ))
    }

    pub(super) fn ordered_points(
        &self,
        documents: &Documents,
        anchor: SelectionPoint,
        head: SelectionPoint,
        side: Option<SectionSource>,
    ) -> Result<(SelectionPoint, SelectionPoint)> {
        let first = if anchor.file != head.file {
            anchor.file < head.file
        } else if anchor.source == head.source {
            anchor.offset <= head.offset
        } else {
            let editor = self
                .editor(head.file)
                .context("the comparison is loading")?;
            let layout = if side.is_some() {
                Layout::Split
            } else {
                Layout::Unified
            };
            let boundary = |point: SelectionPoint| {
                editor.unified_boundary(documents, layout, point.source, point.offset, false)
            };
            boundary(anchor) <= boundary(head)
        };
        Ok(if first {
            (anchor, head)
        } else {
            (head, anchor)
        })
    }

    pub(super) fn navigate(
        &mut self,
        documents: &mut Documents,
        command: TextCommand,
        motion: ExcerptMotion,
        origin: Option<JumpLocation>,
    ) -> Result<()> {
        self.ensure_motion_ready()?;
        if let Some(selection) = &self.text_selection {
            self.ensure_selection_head_ready(selection)?;
        }
        self.cancel_hunk_jump();
        let editor = self
            .active_editor()
            .context("wait for the Git comparison to finish")?;
        let (source, offset) = self
            .active_source(documents)
            .context("the section is loading")?;
        let text = editor
            .section_source(documents, source)
            .context("the source is loading")?;
        let id = if source == SectionSource::Baseline {
            BASELINE_VIEW
        } else {
            editor.pane.view_id
        };
        let view = text.view(id);
        let selection = view.selection().primary();
        let side = self.text_selection.as_ref().map_or_else(
            || editor.split_side(self.effective_layout()),
            |selection| selection.split_side,
        );
        let head = SelectionPoint {
            file: self.active,
            source,
            offset,
        };
        let anchor = self.text_selection.as_ref().map_or_else(
            || SelectionPoint {
                offset: text.selection_anchor(id),
                ..head
            },
            |selection| selection.anchor,
        );
        let column = motion.vertical().then(|| text.vertical_column(id));
        let mode = self
            .text_selection
            .as_ref()
            .map_or_else(|| view.text_mode(), |selection| selection.mode.clone());
        let selecting = motion.linewise() || mode == TextMode::Select;
        let marker = editor.cursor_on_fold_marker(documents) && !motion.from_boundary();
        let path = if motion.linewise() && !marker {
            let (first, last) = self.ordered_points(documents, anchor, head, side)?;
            Navigation::lines(
                motion,
                self.motion_point(first, documents)?,
                self.motion_point(last, documents)?,
                self.files.len(),
            )
        } else {
            Navigation::new(
                motion,
                MotionTarget {
                    file: self.active,
                    source,
                    range: selection,
                },
                self.files.len(),
            )
        };
        let anchor = if selecting {
            Some(SelectionAnchor {
                point: anchor,
                split_side: side,
                revision: self
                    .source_revision(anchor.file, documents)
                    .context("the selected comparison is loading")?,
            })
        } else {
            None
        };
        self.navigation = Some(PendingMotion {
            path,
            side,
            mode,
            anchor,
            register: view.selected_register(),
            jump: command.starts_jump(),
            origin,
            column,
        });
        self.active_editor_mut().unwrap().take_hunk_count(documents);
        Ok(())
    }

    pub(super) fn advance_motion(
        &mut self,
        documents: &mut Documents,
    ) -> Option<Option<JumpLocation>> {
        let mut pending = self.navigation.take()?;
        if let Some(anchor) = pending.anchor
            && self.source_revision(anchor.point.file, documents) != Some(anchor.revision)
        {
            self.invalidate_selection();
            return None;
        }
        let layout = if pending.side.is_some() {
            Layout::Split
        } else {
            Layout::Unified
        };
        let path = &mut pending.path;
        loop {
            if path.file >= self.files.len() {
                return None;
            }
            if self.hunk_pending(path.file, documents) {
                self.navigation = Some(pending);
                return None;
            }
            if let Some(editor) = self.editor(path.file) {
                let from_marker = editor.cursor_on_fold_marker(documents) && path.start_after_gap();
                let direction = from_marker.then(|| {
                    if path.motion.backward() {
                        ScrollDirection::Up
                    } else {
                        ScrollDirection::Down
                    }
                });
                let mut runs = editor.visible_runs(documents, layout, pending.side, direction);
                if path.motion.backward() {
                    runs.reverse();
                }
                if runs.into_iter().any(|(source, mut lines)| {
                    editor
                        .section_source(documents, source)
                        .is_some_and(|text| {
                            if pending.anchor.is_some()
                                && lines.end == text.line_count()
                                && text.line_to_char(lines.end - 1) == text.rope().len_chars()
                            {
                                lines.end -= 1;
                            }
                            !lines.is_empty() && path.visit(source, text, lines)
                        })
                }) {
                    break;
                }
            }
            if !path.advance(self.files.len()) {
                break;
            }
        }
        let target = path.target.take()?;
        let source = target.source;
        let head = SelectionPoint {
            file: target.file,
            source,
            offset: target.range.from(),
        };
        if let Some(anchor) = pending.anchor {
            self.apply_selection_motion(documents, &pending, anchor, head, target.range)?;
        } else {
            self.text_selection = None;
            self.active = head.file;
            self.enter_row = None;
            let editor = self.active_editor_mut()?;
            editor.move_section_cursor(documents, source, |text, id| {
                text.set_text_mode(id, TextMode::Normal)
                    .expect("every section has a normal mode");
                if let Some(column) = pending.column {
                    let line = text.rope().char_to_line(head.offset);
                    text.goto_vertical_line(id, line, column);
                } else {
                    text.restore_selection(id, target.range.into());
                }
                if pending.jump {
                    text.reveal_jump(id);
                }
            });
            if pending.side == Some(SectionSource::Current) {
                editor.follow_split_deletion();
            }
        }
        self.cursor = ViewportCursor::Last(None);
        Some(pending.origin)
    }

    fn apply_selection_motion(
        &mut self,
        documents: &mut Documents,
        pending: &PendingMotion,
        mut anchor: SelectionAnchor,
        mut head: SelectionPoint,
        range: zess_text::Range,
    ) -> Option<()> {
        let path = &pending.path;
        let source = head.source;
        if let Some(line) = &path.line_anchor {
            let backward = path.motion.backward();
            let (_, text) = self
                .selection_source(line.file, line.source, documents)
                .ok()?;
            anchor.point = SelectionPoint {
                file: line.file,
                source: line.source,
                offset: if backward {
                    text.previous_grapheme_boundary(line.range.head)
                } else {
                    line.range.anchor
                },
            };
            anchor.revision = self.source_revision(line.file, documents)?;
            if !backward {
                let (_, text) = self.selection_source(head.file, source, documents).ok()?;
                head.offset = text.previous_grapheme_boundary(range.head);
            }
        } else if !path.motion.searching() {
            let (_, text) = self.selection_source(head.file, source, documents).ok()?;
            head.offset = range.cursor(text.rope().slice(..));
        }
        if let Some(column) = pending.column {
            let (_, text) = self.selection_source(head.file, source, documents).ok()?;
            let row = text.rope().char_to_line(head.offset);
            head.offset = text.vertical_offset(row, column);
        }
        let mut selection = ProjectSelection::new(anchor, head, pending.mode.clone());
        if let Some(previous) = self.text_selection.take() {
            selection.sources.extend(previous.sources);
            selection.register = previous.register;
        }
        selection.register = pending.register.or(selection.register);
        self.text_selection = Some(selection);
        let _ = self.execute_at_head(documents, TextCommand::Escape);
        self.move_selection_head(documents, head);
        self.restore_source_selection(documents);
        Some(())
    }
}

impl Workbench {
    pub(in crate::workbench) fn start_project_motion(
        &mut self,
        command: TextCommand,
        motion: ExcerptMotion,
        origin: Option<JumpLocation>,
    ) -> Result<()> {
        let project = self
            .git
            .as_mut()
            .and_then(GitWorkspace::project_mut)
            .context("the comparison has closed")?;
        project.update_selection_sources(&self.documents);
        project.navigate(&mut self.documents, command, motion, origin)?;
        self.poll_project_motion();
        Ok(())
    }

    pub(in crate::workbench) fn poll_project_motion(&mut self) -> bool {
        let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut) else {
            return false;
        };
        let Some(origin) = project.advance_motion(&mut self.documents) else {
            if project.navigation.is_some() {
                self.read_git_project(ProjectRead::Hunk);
            }
            return false;
        };
        self.sync_git_project_sidebar();
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
        self.read_git_project(ProjectRead::Selection);
        self.record_jump(origin);
        true
    }
}
