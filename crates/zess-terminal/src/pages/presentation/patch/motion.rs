use anyhow::Result;
use zess_text::{Registers, TextCommand, TextEffect, TextMode};

use super::{DiffText, PREVIEW_VIEW, Point, Range, SectionSource};

impl DiffText {
    pub(super) fn focus(&mut self, file: usize, side: SectionSource) {
        if self.active == file && self.side == side {
            return;
        }
        let mode = self.buffer().view(PREVIEW_VIEW).text_mode();
        self.buffer_mut().cancel_pending_command(PREVIEW_VIEW);
        self.active = file;
        self.side = side;
        self.buffer_mut()
            .set_text_mode(PREVIEW_VIEW, mode)
            .expect("a mode from another read-only preview must be valid here");
        self.other_anchor = None;
        self.patch_selection = None;
    }

    fn head(&self) -> Point {
        let buffer = self.buffer();
        Point {
            file: self.active,
            offset: buffer
                .view(PREVIEW_VIEW)
                .selection()
                .primary()
                .cursor(buffer.rope().slice(..)),
        }
    }

    pub(super) fn anchor(&self) -> Point {
        self.other_anchor.unwrap_or_else(|| Point {
            file: self.active,
            offset: self.buffer().selection_anchor(PREVIEW_VIEW),
        })
    }

    pub(super) fn select_point(&mut self, anchor: Option<Point>, offset: usize) {
        let local = anchor.filter(|point| point.file == self.active);
        self.other_anchor = anchor.filter(|point| point.file != self.active);
        let buffer = self.buffer_mut();
        if let Some(point) = local {
            buffer.select_at(PREVIEW_VIEW, point.offset, false);
        }
        buffer.select_at(PREVIEW_VIEW, offset, local.is_some());
    }

    pub(super) fn section_selection(&self, file: usize) -> Option<Range<usize>> {
        let anchor = self.other_anchor?;
        let head = self.head();
        let (first, last) = if anchor.file < head.file {
            (anchor, head)
        } else {
            (head, anchor)
        };
        let source = self.sections.documents()[file].source(self.side);
        if !(first.file..=last.file).contains(&file) || source.raw.is_empty() {
            return None;
        }
        let start = if file == first.file { first.offset } else { 0 };
        let end = if file == last.file {
            source.buffer.grapheme_end(last.offset)
        } else {
            source.buffer.rope().len_chars()
        };
        Some(start..end)
    }

    fn yank_sections(&mut self, command: TextCommand, registers: &Registers) -> Result<TextEffect> {
        let mut text = String::new();
        let mut first = true;
        for (file, section) in self.sections.documents().iter().enumerate() {
            let Some(range) = self.section_selection(file) else {
                continue;
            };
            if !first {
                text.push('\n');
            }
            first = false;
            text.extend(section.source(self.side).buffer.rope().slice(range).chars());
        }
        let register = self
            .buffer()
            .view(PREVIEW_VIEW)
            .selected_register()
            .unwrap_or('"');
        let mut effect = TextEffect::default();
        if command == TextCommand::YankToClipboard {
            effect.clipboard = Some(text);
            effect.message = Some("Clipboard write requested".into());
        } else {
            let contents = registers.write(register, vec![text])?;
            if register == '*' {
                effect.primary_clipboard = contents;
            } else {
                effect.clipboard = contents;
            }
            effect.message = Some("yanked 1 selection(s)".into());
        }
        self.buffer_mut()
            .set_text_mode(PREVIEW_VIEW, TextMode::Normal)?;
        Ok(effect)
    }

    fn move_between_sections(&mut self, command: TextCommand, height: usize) -> Option<TextEffect> {
        use crate::multi_buffer::navigation::{Navigation, Target};
        let view = self.buffer().view(PREVIEW_VIEW);
        if view.selection_count() != 1 {
            return None;
        }
        if command == TextCommand::FlipSelections {
            let anchor = self.other_anchor?;
            let head = self.head();
            self.focus(anchor.file, self.side);
            self.select_point(Some(head), anchor.offset);
            return Some(TextEffect::default());
        }
        let motion = zess_text::ExcerptMotion::new(command, view.command_count().value(), height)?;
        let jump = command.starts_jump();
        let sections = self.sections.documents();
        let source = |file: usize| sections[file].source(self.side);
        let head = self.head();
        let anchor = self.anchor();
        let point = |point: Point| Target {
            file: point.file,
            source: (),
            range: zess_text::Range::point(point.offset),
        };
        let mut path = if motion.linewise() {
            let (first, last) = if (head.file, head.offset) < (anchor.file, anchor.offset) {
                (head, anchor)
            } else {
                (anchor, head)
            };
            Navigation::lines(
                motion,
                (point(first), &source(first.file).buffer),
                (point(last), &source(last.file).buffer),
                sections.len(),
            )
        } else {
            Navigation::new(
                motion,
                Target {
                    file: head.file,
                    source: (),
                    range: view.selection().primary(),
                },
                sections.len(),
            )
        };
        loop {
            let section = source(path.file);
            if !section.raw.is_empty() && path.visit((), &section.buffer, 0..section.raw.len()) {
                break;
            }
            if !path.advance(sections.len()) {
                break;
            }
        }
        let Some(target) = path.target else {
            self.buffer_mut().cancel_pending_command(PREVIEW_VIEW);
            return Some(TextEffect::default());
        };
        let text = &source(target.file).buffer;
        let mut offset = target.range.cursor(text.rope().slice(..));
        let anchor = if let Some(line) = path.line_anchor {
            let start = &source(line.file).buffer;
            if path.motion.backward() {
                Some(Point {
                    file: line.file,
                    offset: start.previous_grapheme_boundary(line.range.head),
                })
            } else {
                Some(Point {
                    file: line.file,
                    offset: line.range.anchor,
                })
            }
        } else {
            (view.text_mode() == TextMode::Select).then_some(anchor)
        };
        if path.motion.vertical() {
            let row = text.rope().char_to_line(offset);
            offset = text.vertical_offset(row, self.buffer().vertical_column(PREVIEW_VIEW));
        }
        self.buffer_mut().cancel_pending_command(PREVIEW_VIEW);
        self.focus(target.file, self.side);
        if anchor.is_some() || path.motion.vertical() {
            self.select_point(anchor, offset);
        } else {
            self.other_anchor = None;
            self.buffer_mut()
                .restore_selection(PREVIEW_VIEW, target.range.into());
        }
        if jump {
            self.buffer_mut().reveal_jump(PREVIEW_VIEW);
        }
        self.patch_selection = None;
        Some(TextEffect {
            jumped: jump,
            ..TextEffect::default()
        })
    }

    pub(in crate::pages::presentation) fn execute(
        &mut self,
        command: TextCommand,
        height: usize,
        registers: Registers,
    ) -> Result<TextEffect> {
        if self.sections.documents().len() > 1 {
            if self.other_anchor.is_some()
                && matches!(command, TextCommand::Yank | TextCommand::YankToClipboard)
            {
                return self.yank_sections(command, &registers);
            }
            if let Some(effect) = self.move_between_sections(command, height) {
                return Ok(effect);
            }
        }
        let previous = self.other_anchor.and_then(|_| {
            let view = self.buffer().view(PREVIEW_VIEW);
            (view.text_mode() != TextMode::Select).then(|| view.selection().clone())
        });
        self.buffer_mut().set_registers(registers);
        let result = self.buffer_mut().execute(PREVIEW_VIEW, command);
        if self.other_anchor.is_some()
            && command != TextCommand::SelectAll
            && (matches!(
                command,
                TextCommand::CollapseSelection | TextCommand::Escape
            ) || previous
                .as_ref()
                .is_some_and(|selection| self.buffer().view(PREVIEW_VIEW).selection() != selection))
        {
            self.other_anchor = None;
        }
        self.retain_patch_selection();
        result
    }
}
