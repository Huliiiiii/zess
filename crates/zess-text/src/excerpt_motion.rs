use std::ops;

use helix_core::{
    Range,
    graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
    movement::{self, Movement},
};
use helix_stdx::rope::RopeSliceExt;

use super::{TextBuffer, TextCommand};

/// One command can consume several visible spans, possibly in different documents.
pub struct ExcerptMotion {
    command: TextCommand,
    remaining: usize,
    regex: Option<helix_stdx::rope::Regex>,
}

impl ExcerptMotion {
    pub fn new(command: TextCommand, count: Option<usize>, height: usize) -> Option<Self> {
        use TextCommand::*;
        let remaining = match command {
            GotoFileStart => count.unwrap_or(1),
            GotoFileEnd => count.unwrap_or(usize::MAX),
            ExtendLines => 1,
            SelectAll => usize::MAX,
            PageHalfUp | PageHalfDown => {
                let direction = if command == PageHalfUp {
                    zess_ui::ScrollDirection::Up
                } else {
                    zess_ui::ScrollDirection::Down
                };
                zess_ui::HalfPageScroll::new(height, count.unwrap_or(1), direction).distance()
            }
            GotoLineStart | GotoFirstNonwhitespace | GotoLineEnd => 1,
            MoveUp
            | MoveDown
            | SelectLines
            | SelectLinesAbove
            | MoveWordStartForward
            | MoveWordStartBackward
            | MoveWordEndForward
            | MoveLongWordStartForward
            | MoveLongWordStartBackward
            | MoveLongWordEndForward
            | MoveLeft
            | MoveRight
            | GotoNextParagraph
            | GotoPreviousParagraph => count.unwrap_or(1),
            _ => return None,
        };
        Some(Self {
            command,
            remaining,
            regex: None,
        })
    }

    pub fn search(
        buffer: &TextBuffer,
        pattern: &str,
        backward: bool,
        count: usize,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            command: if backward {
                TextCommand::SearchPrevious
            } else {
                TextCommand::SearchNext
            },
            remaining: count,
            regex: Some(buffer.build_regex(pattern)?),
        })
    }

    pub const fn backward(&self) -> bool {
        use TextCommand::*;
        matches!(
            self.command,
            MoveLeft
                | MoveUp
                | PageHalfUp
                | SelectLinesAbove
                | MoveWordStartBackward
                | MoveLongWordStartBackward
                | GotoPreviousParagraph
                | SearchPrevious
        )
    }

    pub const fn from_boundary(&self) -> bool {
        matches!(
            self.command,
            TextCommand::GotoFileStart | TextCommand::GotoFileEnd | TextCommand::SelectAll
        )
    }

    pub const fn linewise(&self) -> bool {
        matches!(
            self.command,
            TextCommand::SelectLines
                | TextCommand::SelectLinesAbove
                | TextCommand::ExtendLines
                | TextCommand::SelectAll
        )
    }

    pub const fn vertical(&self) -> bool {
        matches!(
            self.command,
            TextCommand::MoveUp
                | TextCommand::MoveDown
                | TextCommand::PageHalfUp
                | TextCommand::PageHalfDown
        )
    }

    /// The first line counts once unless the existing selection already covers it.
    pub fn include_current_line(&mut self, complete: bool) {
        if self.command == TextCommand::ExtendLines || !complete {
            self.remaining = self.remaining.saturating_sub(1);
        }
    }

    pub const fn searching(&self) -> bool {
        self.regex.is_some()
    }

    pub const fn complete(&self) -> bool {
        self.remaining == 0
    }

    /// Lines and the resulting directed selection are in source coordinates.
    /// Only the starting span has an existing selection.
    pub fn visit(
        &mut self,
        buffer: &TextBuffer,
        lines: ops::Range<usize>,
        selection: Option<Range>,
    ) -> Option<Range> {
        let start = buffer.line_to_char(lines.start);
        let cursor = selection.map(|range| range.cursor(buffer.rope().slice(..)));
        if matches!(
            self.command,
            TextCommand::GotoLineStart
                | TextCommand::GotoFirstNonwhitespace
                | TextCommand::GotoLineEnd
        ) {
            let row = buffer.rope().char_to_line(cursor?);
            let offset = buffer.line_target(self.command, row);
            self.remaining = 0;
            return Some(Range::point(offset));
        }
        if self.vertical() || self.linewise() {
            let backward = self.backward();
            let edge = if backward { lines.start } else { lines.end - 1 };
            let available = cursor.map_or(lines.len(), |position| {
                edge.abs_diff(buffer.rope().char_to_line(position))
            });
            let distance = self.remaining.min(available);
            if distance == 0 && !self.linewise() {
                return None;
            }
            self.remaining -= distance;
            let line = if backward {
                edge + available - distance
            } else {
                edge - (available - distance)
            };
            let offset = buffer.line_to_char(line);
            if self.linewise() {
                return Some(Range::new(offset, buffer.line_to_char(line + 1)));
            }
            return Some(Range::point(offset));
        }
        if self.from_boundary() {
            let distance = self.remaining.min(lines.len());
            self.remaining -= distance;
            let point = buffer.line_to_char(lines.start + distance - 1);
            return Some(Range::point(point));
        }

        let end = buffer.line_to_char(lines.end);
        let slice = buffer.rope().slice(start..end);
        if let Some(regex) = &self.regex {
            let backward = self.backward();
            let bounds = match selection {
                Some(range) if backward => start..range.from(),
                Some(range) => range.to()..end,
                None => start..end,
            };
            if bounds.start >= bounds.end {
                return None;
            }
            let input = slice.regex_input_at_bytes(
                slice.char_to_byte(bounds.start - start)..slice.char_to_byte(bounds.end - start),
            );
            let mut matches = regex.find_iter(input);
            let found = if backward {
                matches.last()
            } else {
                matches.next()
            }?;
            self.remaining -= 1;
            return Some(Range::new(
                start + slice.byte_to_char(found.start()),
                start + slice.byte_to_char(found.end()),
            ));
        }

        let backward = self.backward();
        let last = if lines.end == buffer.line_count() {
            slice.len_chars()
        } else {
            prev_grapheme_boundary(slice, slice.len_chars())
        };
        let mut range = if let Some(selection) = selection {
            Range::new(
                selection.anchor.clamp(start, end) - start,
                selection.head - start,
            )
        } else {
            self.remaining -= 1;
            Range::point(if backward { last } else { 0 }).min_width_1(slice)
        };
        // A counted paragraph motion extends its first range. Word motions
        // choose a fresh anchor at each word boundary.
        let mut paragraph = Movement::Move;
        while self.remaining > 0 {
            let position = range.cursor(slice);
            use TextCommand::*;
            let target = match self.command {
                MoveRight => Range::point(next_grapheme_boundary(slice, position)),
                MoveLeft => Range::point(prev_grapheme_boundary(slice, position)),
                MoveWordStartForward => movement::move_next_word_start(slice, range, 1),
                MoveWordEndForward => movement::move_next_word_end(slice, range, 1),
                MoveWordStartBackward => movement::move_prev_word_start(slice, range, 1),
                MoveLongWordStartForward => movement::move_next_long_word_start(slice, range, 1),
                MoveLongWordEndForward => movement::move_next_long_word_end(slice, range, 1),
                MoveLongWordStartBackward => movement::move_prev_long_word_start(slice, range, 1),
                GotoNextParagraph => movement::move_next_paragraph(slice, range, 1, paragraph),
                GotoPreviousParagraph => movement::move_prev_paragraph(slice, range, 1, paragraph),
                _ => {
                    unreachable!("search and boundary commands are handled before relative motions")
                }
            };
            let cursor = target.cursor(slice);
            if cursor > last {
                break;
            }
            range = target;
            if cursor == position {
                break;
            }
            self.remaining -= 1;
            paragraph = Movement::Extend;
        }
        Some(Range::new(start + range.anchor, start + range.head))
    }
}
