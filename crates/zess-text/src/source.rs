use std::ops::{Range, RangeInclusive};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use helix_core::{
    LineEnding, RopeSlice,
    chars::char_is_word,
    textobject::{TextObject, textobject_word},
};
use helix_stdx::rope::RopeSliceExt;
use unicode_width::UnicodeWidthStr;
use zess_plugin::{SelectedLines, SourceRevision};

use super::{PreviewViewport, TextBuffer, TextEffect};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub enum SourceCopyCommand {
    Word,
    SymbolName,
    LongWord,
    FileName,
    RelativePath,
    RelativePathWithLocation,
    RelativePathWithLineRange,
}

impl SourceCopyCommand {
    pub const WORD_ARGUMENT: &'static str = "word";

    pub const ALL: [Self; 7] = [
        Self::Word,
        Self::SymbolName,
        Self::LongWord,
        Self::FileName,
        Self::RelativePath,
        Self::RelativePathWithLocation,
        Self::RelativePathWithLineRange,
    ];

    pub fn from_command(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.command() == name)
    }

    pub fn with_argument(self, argument: Option<&str>) -> Self {
        match (self, argument) {
            (Self::SymbolName, Some(Self::WORD_ARGUMENT)) => Self::Word,
            _ => self,
        }
    }

    pub const fn command(self) -> &'static str {
        match self {
            Self::Word => "copy-word",
            Self::SymbolName => "copy-symbol-name",
            Self::LongWord => "copy-long-word",
            Self::FileName => "copy-file-name",
            Self::RelativePath => "copy-relative-path",
            Self::RelativePathWithLocation => "copy-location",
            Self::RelativePathWithLineRange => "copy-range",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Word => "Copy word",
            Self::SymbolName => "Copy qualified symbol name",
            Self::LongWord => "Copy long word",
            Self::FileName => "Copy file name",
            Self::RelativePath => "Copy relative path",
            Self::RelativePathWithLocation => "Copy relative path with location",
            Self::RelativePathWithLineRange => "Copy relative path with line range",
        }
    }
}

/// Visible source on one logical line. Positions and highlights use document character offsets.
pub struct SourceLine {
    pub line: usize,
    pub first_char: usize,
    pub first_column: usize,
    pub end_of_line: bool,
    pub highlights: Vec<(Range<usize>, String)>,
    pub text: String,
}

pub(super) fn cell_width(grapheme: RopeSlice<'_>, column: usize, tab_width: usize) -> usize {
    if grapheme == "\t" {
        tab_width - column % tab_width
    } else {
        grapheme
            .as_str()
            .map_or_else(
                || UnicodeWidthStr::width(grapheme.to_string().as_str()),
                UnicodeWidthStr::width,
            )
            .max(1)
    }
}

impl TextEffect {
    fn source_copy(value: String) -> Self {
        Self {
            clipboard: Some(value),
            message: Some("Clipboard write requested".into()),
            ..Self::default()
        }
    }
}

impl TextBuffer {
    pub fn selected_line_range(&self, view: u64) -> Result<RangeInclusive<usize>> {
        let view = self.views.get(&view).context("No active text selection")?;
        let text = self.rope.slice(..);
        view.check_visible_selection(text)?;
        let [range] = view.selection().ranges() else {
            anyhow::bail!("Select a single continuous range");
        };
        let (first, last) = range.line_range(text);
        Ok(first..=last)
    }

    pub fn selected_snapshot_lines(
        &self,
        view: u64,
        id: &zess_plugin::SnapshotId,
    ) -> Result<SelectedLines> {
        let path = id.path.clone().into();
        let source = match id.index_representation() {
            Some(representation) => SourceRevision::Index {
                path,
                representation,
            },
            None => SourceRevision::Commit {
                path,
                commit: id.commit.clone(),
            },
        };
        self.selected_lines(view, source, None)
    }

    fn source_line_range(
        &self,
        view: u64,
        projected: Option<Range<usize>>,
    ) -> Result<RangeInclusive<usize>> {
        let Some(range) = projected else {
            return self.selected_line_range(view);
        };
        let (first, last) =
            helix_core::Range::new(range.start, range.end).line_range(self.rope.slice(..));
        Ok(first..=last)
    }

    pub fn selected_lines(
        &self,
        view: u64,
        source: SourceRevision,
        projected: Option<Range<usize>>,
    ) -> Result<SelectedLines> {
        let lines = self.source_line_range(view, projected)?;
        let start = self.line_to_char(*lines.start());
        let end = self.line_to_char(*lines.end() + 1);
        let code = self.rope.slice(start..end);
        ensure!(
            code.len_bytes() <= SelectedLines::MAX_BYTES,
            "Selection is too large to quote"
        );
        let quote = SelectedLines {
            source,
            start_line: lines.start() + 1,
            end_line: lines.end() + 1,
            code: code.to_string(),
        };
        quote.validate()?;
        Ok(quote)
    }

    pub fn copy_line_range(
        &self,
        view: u64,
        path: &str,
        projected: Option<Range<usize>>,
    ) -> Result<TextEffect> {
        let lines = self.source_line_range(view, projected)?;
        let first = lines.start() + 1;
        let last = lines.end() + 1;
        let value = if first == last {
            format!("{path}:{first}")
        } else {
            format!("{path}:{first}-{last}")
        };
        Ok(TextEffect::source_copy(value))
    }

    pub fn word_at(&self, line: usize, column: usize) -> Option<String> {
        let line = self.rope.get_line(line)?;
        if column >= line.len_chars() {
            return None;
        }
        let suffix = line
            .chars_at(column)
            .take_while(|&ch| char_is_word(ch))
            .count();
        if suffix == 0 {
            return None;
        }
        let prefix = line
            .chars_at(column)
            .reversed()
            .take_while(|&ch| char_is_word(ch))
            .count();
        Some(line.slice(column - prefix..column + suffix).to_string())
    }

    pub fn copy_source(
        &mut self,
        id: u64,
        command: SourceCopyCommand,
        relative_path: Option<&str>,
    ) -> Result<TextEffect> {
        self.ensure_view(id);
        self.cancel_pending_command(id);
        let view = self.view(id);
        let text = self.rope.slice(..);
        view.check_visible_selection(text)?;
        let (line, column) = view.cursor();
        let workspace_path =
            || relative_path.context("The focused source has no workspace-relative path");
        let value = match command {
            SourceCopyCommand::Word | SourceCopyCommand::SymbolName => {
                self.word_at(line, column)
                    .context("No symbol name under the cursor")?
            }
            SourceCopyCommand::LongWord => {
                let range = view.selection().primary();
                ensure!(
                    text.get_char(range.cursor(text))
                        .is_some_and(|ch| !ch.is_whitespace()),
                    "No long word under the cursor"
                );
                textobject_word(text, range, TextObject::Inside, 1, true)
                    .fragment(text)
                    .into_owned()
            }
            SourceCopyCommand::FileName => relative_path
                .map(Path::new)
                .or_else(|| self.path())
                .and_then(Path::file_name)
                .context("The focused source has no file name")?
                .to_string_lossy()
                .into_owned(),
            SourceCopyCommand::RelativePath => workspace_path()?.to_owned(),
            SourceCopyCommand::RelativePathWithLocation => {
                let path = workspace_path()?;
                format!("{path}:{}:{}", line + 1, column + 1)
            }
            SourceCopyCommand::RelativePathWithLineRange => {
                return self.copy_line_range(id, workspace_path()?, None);
            }
        };
        Ok(TextEffect::source_copy(value))
    }

    pub fn tab_width(&self) -> usize {
        self.indentation().1
    }

    fn source_fragment(
        &mut self,
        line: usize,
        start: usize,
        end: usize,
        first_column: usize,
    ) -> SourceLine {
        let end_of_line = end == self.rope.line_to_char(line) + self.rope.line(line).len_chars();
        let bytes = self.rope.char_to_byte(start)..self.rope.char_to_byte(end);
        let mut highlights = Vec::new();
        if !bytes.is_empty()
            && let Some(language) = &mut self.language
        {
            let spans = language.highlights(&self.rope, bytes.clone());
            let scopes = language.scopes();
            for (range, index) in spans {
                let left = range.start.max(bytes.start);
                let right = range.end.min(bytes.end);
                if left < right
                    && let Some(scope) = scopes.get(index)
                {
                    highlights.push((
                        self.rope.byte_to_char(left)..self.rope.byte_to_char(right),
                        scope.clone(),
                    ));
                }
            }
        }
        SourceLine {
            line,
            first_char: start,
            first_column,
            end_of_line,
            highlights,
            text: self.rope.slice(start..end).to_string(),
        }
    }

    fn unwrapped_source_lines(
        &mut self,
        scroll: usize,
        horizontal: usize,
        width: usize,
        height: usize,
    ) -> Vec<SourceLine> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let tab_width = self.tab_width();
        let right = horizontal.saturating_add(width);
        let mut lines = Vec::new();
        for line in scroll..scroll.saturating_add(height).min(self.rope.len_lines()) {
            let mut pos = self.rope.line_to_char(line);
            let mut column = 0;
            let mut start = None;
            for grapheme in self.rope.line(line).graphemes() {
                if LineEnding::from_rope_slice(&grapheme).is_some() {
                    start.get_or_insert((pos, column));
                    pos += grapheme.len_chars();
                    break;
                }
                if column >= right {
                    break;
                }
                let next = column + cell_width(grapheme, column, tab_width);
                if next > horizontal {
                    start.get_or_insert((pos, column));
                }
                pos += grapheme.len_chars();
                column = next;
            }
            let (first_char, first_column) = start.unwrap_or((pos, column));
            lines.push(self.source_fragment(line, first_char, pos, first_column));
        }
        lines
    }

    pub fn view_source_lines(&mut self, id: u64, width: usize, height: usize) -> Vec<SourceLine> {
        self.layout_text_view(id, width, height);
        let view = self.view(id);
        self.unwrapped_source_lines(view.scroll(), view.horizontal_scroll(), width, height)
    }

    pub fn wrapped_view_source_lines(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        indicator: &str,
    ) -> Vec<SourceLine> {
        let indicator_width = super::wrap_indicator_width(indicator, width);
        let rows = self.layout_wrapped_view(id, width, height, 0, indicator_width);
        rows.into_iter()
            .map(|row| {
                let line = self.rope.char_to_line(row.chars.start);
                let mut fragment =
                    self.source_fragment(line, row.chars.start, row.chars.end, row.first_column);
                fragment.end_of_line = !row.continues;
                fragment
            })
            .collect()
    }

    pub fn surface_source_lines(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
        soft_wrap: bool,
    ) -> Vec<SourceLine> {
        viewport.hit_positions.clear();
        if !soft_wrap || width == 0 {
            self.layout_unwrapped_preview(viewport, width, height);
            return self.unwrapped_source_lines(
                viewport.scroll,
                viewport.horizontal_scroll,
                width,
                height,
            );
        }
        let Some(range) = self.layout_wrapped_preview(viewport, width, height) else {
            return Vec::new();
        };
        if height == 0 {
            return Vec::new();
        }
        let rows = &self.preview_wrap.as_ref().unwrap().rows;
        let last_row = (viewport.scroll.saturating_add(height) - 1).min(rows.len() - 1);
        let last_line = self.rope.char_to_line(rows[last_row]);
        let tab_width = self.tab_width();
        let mut lines = Vec::new();
        for line in self.rope.char_to_line(range.start)..=last_line {
            let row_start = self.rope.line_to_char(line);
            let start = row_start.max(range.start);
            let end = (row_start + self.rope.line(line).len_chars()).min(range.end);
            let first_column = self
                .rope
                .slice(row_start..start)
                .graphemes()
                .fold(0, |col, g| col + cell_width(g, col, tab_width));
            lines.push(self.source_fragment(line, start, end, first_column));
        }
        lines
    }
}
