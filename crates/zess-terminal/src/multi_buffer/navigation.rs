use std::ops::Range;

use zess_text::{ExcerptMotion, Range as SelectionRange, TextBuffer};

pub(crate) struct Target<S> {
    pub file: usize,
    pub source: S,
    pub range: SelectionRange,
}

impl<S> Target<S> {
    fn whole_line(&mut self, text: &TextBuffer) {
        let row = text.rope().char_to_line(self.range.anchor);
        let start = text.line_to_char(row);
        let end = text.line_to_char(row + 1);
        self.range = SelectionRange::new(start, end);
    }
}

pub(crate) struct Navigation<S> {
    pub motion: ExcerptMotion,
    pub file: usize,
    pub target: Option<Target<S>>,
    pub line_anchor: Option<Target<S>>,
    origin: Target<S>,
    started: bool,
    wrapped: bool,
}

impl<S: Copy + Eq> Navigation<S> {
    pub fn new(motion: ExcerptMotion, origin: Target<S>, files: usize) -> Self {
        let file = if motion.from_boundary() {
            if motion.backward() { files - 1 } else { 0 }
        } else {
            origin.file
        };
        Self {
            started: motion.from_boundary(),
            motion,
            file,
            target: None,
            line_anchor: None,
            origin,
            wrapped: false,
        }
    }

    /// The endpoints are ordered by display position, even when they belong to
    /// different sides of a comparison. Count only rows visited after the head.
    pub fn lines(
        mut motion: ExcerptMotion,
        (mut first, start): (Target<S>, &TextBuffer),
        (mut last, end): (Target<S>, &TextBuffer),
        files: usize,
    ) -> Self {
        let from = first.range.anchor;
        let to = last.range.head;
        first.whole_line(start);
        last.whole_line(end);
        let complete = from == first.range.anchor && end.grapheme_end(to) == last.range.head;
        motion.include_current_line(complete);
        let (anchor, mut origin) = if motion.backward() {
            (last, first)
        } else {
            (first, last)
        };
        origin.range = SelectionRange::point(origin.range.anchor);
        let mut path = Self::new(motion, origin, files);
        if !path.motion.from_boundary() {
            path.line_anchor = Some(anchor);
        }
        path
    }

    /// A fold marker sits between visible lines. Its source cursor can be
    /// anywhere inside the fold, so the next run starts without a text cursor.
    pub fn start_after_gap(&mut self) -> bool {
        if self.started {
            return false;
        }
        self.started = true;
        true
    }

    pub fn visit(&mut self, source: S, text: &TextBuffer, lines: Range<usize>) -> bool {
        let first = self.origin.file == self.file && self.origin.source == source;
        let at_origin = first && {
            let offset = if self.motion.searching() && self.motion.backward() {
                self.origin.range.from()
            } else if self.motion.searching() {
                text.previous_grapheme_boundary(self.origin.range.to())
            } else {
                self.origin.range.cursor(text.rope().slice(..))
            };
            lines.contains(&text.rope().char_to_line(offset))
        };
        let cursor = if self.started {
            None
        } else if at_origin {
            self.started = true;
            Some(self.origin.range)
        } else {
            return false;
        };
        if self.motion.linewise() && self.line_anchor.is_none() {
            let first = text.line_to_char(lines.start);
            self.line_anchor = Some(Target {
                file: self.file,
                source,
                range: SelectionRange::new(first, text.line_to_char(lines.start + 1)),
            });
        }
        if let Some(range) = self.motion.visit(text, lines, cursor) {
            self.target = Some(Target {
                file: self.file,
                source,
                range,
            });
        }
        self.motion.complete() || (self.wrapped && at_origin)
    }

    pub fn advance(&mut self, files: usize) -> bool {
        if !self.started || self.wrapped && self.file == self.origin.file {
            return false;
        }
        let backward = self.motion.backward();
        if backward && self.file > 0 {
            self.file -= 1;
        } else if !backward && self.file + 1 < files {
            self.file += 1;
        } else if self.motion.searching() {
            self.wrapped = true;
            self.file = if backward { files - 1 } else { 0 };
        } else {
            return false;
        }
        true
    }
}
