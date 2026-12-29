use std::ops::{Range, RangeInclusive};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_git::patch::{LineKind, PatchRow, RawPatch};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq)]
struct FileIndex(usize);

pub struct Diff {
    pub source: Option<zess_git::DiffSource>,
    commit_parent: Option<String>,
    pub files: Vec<zess_git::FileDiff>,
    pub raw: String,
    pub index: DiffIndex,
    hunks: Vec<Hunk>,
    pub width: usize,
    pub line_number_width: usize,
}

pub struct CommitLine<'a> {
    pub commit: &'a str,
    pub path: &'a str,
    pub line: usize,
}

pub struct DiffIndex {
    pub rows: Vec<Row>,
    selectable: Vec<SelectableRow>,
    pub blocks: Vec<RangeInclusive<usize>>,
}

fn display_line(raw: &str) -> String {
    let mut text = String::new();
    let mut column = 0;
    for grapheme in raw.trim_end_matches(['\r', '\n']).graphemes(true) {
        if grapheme == "\t" {
            let width = 4 - column % 4;
            text.extend(std::iter::repeat_n(' ', width));
            column += width;
        } else {
            text.extend(grapheme.chars().map(super::printable_character));
            column += UnicodeWidthStr::width(grapheme).max(1);
        }
    }
    text
}

fn display_width(raw: &str) -> usize {
    let raw = raw.trim_end_matches(['\r', '\n']);
    if raw.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return raw.len();
    }
    UnicodeWidthStr::width(display_line(raw).as_str())
}

impl Diff {
    pub fn selected_patch_rows(
        &self,
        selection: &Selection,
    ) -> anyhow::Result<(&zess_git::FileDiff, Vec<RangeInclusive<PatchRow>>)> {
        use anyhow::Context;
        let first = selection
            .rows(&self.index)
            .and_then(|mut rows| rows.find(|row| selection.contains(&self.index, *row)))
            .context("Select lines to stage or unstage")?;
        let rows = selection
            .patch_rows(&self.index)
            .context("selected rows have no patch identity")?;
        let file = self
            .file_at(first)
            .context("selected line has no Git file")?;
        anyhow::ensure!(
            selection.rows(&self.index).is_some_and(|rows| rows
                .filter(|row| selection.contains(&self.index, *row))
                .all(|row| self
                    .file_at(row)
                    .is_some_and(|candidate| candidate.target == file.target))),
            "cannot stage a selection across files"
        );
        Ok((file, vec![rows]))
    }

    pub fn new(raw: String) -> Self {
        let (index, hunks) = DiffIndex::from_raw(&raw);
        let width = index
            .rows
            .iter()
            .map(|row| display_width(&raw[row.bytes.clone()]))
            .max()
            .unwrap_or(0);
        let line_number_width = index
            .rows
            .iter()
            .filter_map(|row| row.new_line.or(row.old_line))
            .max()
            .unwrap_or(0)
            .to_string()
            .len();
        Self {
            source: None,
            commit_parent: None,
            files: Vec::new(),
            raw,
            index,
            hunks,
            width,
            line_number_width,
        }
    }

    pub fn from_git(diff: zess_git::GitDiff) -> Self {
        let mut result = Self::new(String::new());
        result.source = Some(diff.source);
        result.commit_parent = diff.commit_parent;
        result.files = diff.files;
        for (file, patch) in result.files.iter().enumerate() {
            let parsed = Self::new(patch.raw.clone());
            let row_offset = result.index.rows.len();
            let byte_offset = result.raw.len();
            let hunk_offset = result.hunks.len();
            let block_offset = result.index.blocks.len();
            result.raw.push_str(&patch.raw);
            for (local, mut row) in parsed.index.rows.into_iter().enumerate() {
                row.bytes = row.bytes.start + byte_offset..row.bytes.end + byte_offset;
                row.file = Some(FileIndex(file));
                row.patch_row = Some(PatchRow(local));
                row.hunk = row.hunk.map(|hunk| hunk + hunk_offset);
                row.block = row.block.map(|block| block + block_offset);
                result.index.rows.push(row);
            }
            result
                .hunks
                .extend(parsed.hunks.into_iter().map(|mut hunk| {
                    hunk.file = Some(FileIndex(file));
                    hunk
                }));
            result.index.blocks.extend(
                parsed
                    .index
                    .blocks
                    .into_iter()
                    .map(|block| block.start() + row_offset..=block.end() + row_offset),
            );
            result.index.selectable.extend(
                parsed
                    .index
                    .selectable
                    .into_iter()
                    .map(|row| SelectableRow(row.0 + row_offset)),
            );
            result.width = result.width.max(parsed.width);
            result.line_number_width = result.line_number_width.max(parsed.line_number_width);
        }
        result
    }

    pub fn matches_git(&self, diff: &zess_git::GitDiff) -> bool {
        self.source.as_ref() == Some(&diff.source)
            && self.commit_parent == diff.commit_parent
            && self.files.len() == diff.files.len()
            && self
                .files
                .iter()
                .zip(&diff.files)
                .all(|(left, right)| left.target == right.target && left.raw == right.raw)
    }

    pub fn commit_line(
        &self,
        row: usize,
        side: Option<zess_protocol::workspace_view::SectionSource>,
    ) -> Option<CommitLine<'_>> {
        let zess_git::DiffSource::Commit { commit } = self.source.as_ref()? else {
            return None;
        };
        let metadata = self.index.rows.get(row)?;
        let (commit, line) = if metadata.is_baseline(side) {
            (self.commit_parent.as_deref()?, metadata.old_line?)
        } else {
            (commit.as_str(), metadata.new_line?)
        };
        Some(CommitLine {
            commit,
            path: self.source_path(row, side)?,
            line: line.checked_sub(1)?,
        })
    }

    pub fn source_path(
        &self,
        row: usize,
        side: Option<zess_protocol::workspace_view::SectionSource>,
    ) -> Option<&str> {
        let target = &self.file_at(row)?.target;
        if self.index.rows[row].is_baseline(side) {
            Some(target.original_path.as_deref().unwrap_or(&target.path))
        } else {
            Some(&target.path)
        }
    }

    pub fn file_at(&self, row: usize) -> Option<&zess_git::FileDiff> {
        self.files.get(self.file_index(row)?)
    }

    pub fn file_index(&self, row: usize) -> Option<usize> {
        self.index.rows.get(row)?.file.map(|file| file.0)
    }

    pub fn line(&self, row: usize) -> &str {
        self.index
            .rows
            .get(row)
            .map_or("", |row| self.raw[row.bytes.clone()].trim_end_matches('\n'))
    }

    pub fn source_text(&self, row: usize) -> Option<&str> {
        let metadata = self.index.rows.get(row)?;
        if !metadata.is_selectable() {
            return None;
        }
        let line = &self.raw[metadata.bytes.start + 1..metadata.bytes.end];
        if self.index.rows.get(row + 1).and_then(|row| row.kind) == Some(LineKind::NoNewline) {
            return Some(line.trim_end_matches('\n'));
        }
        Some(line)
    }

    fn same_position(&self, row: usize, previous: &Self, old_row: usize) -> bool {
        let current = &self.index.rows[row];
        let old = &previous.index.rows[old_row];
        let old_target = previous.file_at(old_row).map(|file| &file.target);
        current.old_line == old.old_line
            && current.new_line == old.new_line
            && self.file_at(row).map(|file| &file.target) == old_target
    }

    pub fn same_source_row(&self, row: usize, previous: &Self, old_row: usize) -> bool {
        self.same_position(row, previous, old_row)
            && self.source == previous.source
            && self.source_text(row) == previous.source_text(old_row)
    }

    pub fn matching_row(&self, previous: &Self, old_row: usize) -> Option<usize> {
        let mut matches = self
            .index
            .selectable
            .iter()
            .filter(|head| self.same_source_row(head.0, previous, old_row));
        let row = matches.next()?.0;
        matches.next().is_none().then_some(row)
    }

    pub fn display_line(&self, row: usize) -> String {
        display_line(self.line(row))
    }

    pub fn map_old_line(&self, target: Option<&zess_git::DiffTarget>, line: usize) -> usize {
        let file = if let Some(target) = target {
            let Some(index) = self.files.iter().position(|file| &file.target == target) else {
                return line;
            };
            Some(FileIndex(index))
        } else {
            None
        };
        let mut mapped_line = line;
        for (index, hunk) in self.hunks.iter().enumerate() {
            if hunk.file != file {
                continue;
            }
            if line < hunk.old_start {
                break;
            }
            let old_end = hunk.old_start + hunk.old_len;
            if line < old_end {
                return self
                    .index
                    .rows
                    .iter()
                    .find(|row| row.hunk == Some(index) && row.old_line == Some(line + 1))
                    .and_then(|row| row.source_line)
                    .unwrap_or(hunk.new_start);
            }
            let new_end = hunk.new_start + hunk.new_len;
            mapped_line = new_end.saturating_add(line - old_end);
        }
        mapped_line
    }

    pub fn search(
        &self,
        pattern: &str,
        row: Option<usize>,
        forward: bool,
    ) -> anyhow::Result<Option<SelectableRow>> {
        let index = &self.index;
        let text = &self.raw;
        let crlf = text
            .split_inclusive('\n')
            .next()
            .is_some_and(|line| line.ends_with("\r\n"));
        let regex = helix_core::regex::RegexBuilder::new(pattern)
            .case_insensitive(!pattern.chars().any(char::is_uppercase))
            .multi_line(true)
            .crlf(crlf)
            .build()?;
        let mut first = None;
        let mut last = None;
        let mut next = None;
        let mut previous = None;
        for found in regex.find_iter(text) {
            let found_row = index
                .rows
                .partition_point(|row| row.bytes.end <= found.start())
                .min(index.rows.len().saturating_sub(1));
            let Some(found_head) = index.selectable_at(found_row) else {
                continue;
            };
            first.get_or_insert(found_head);
            last = Some(found_head);
            if row.is_none_or(|row| found_row > row) {
                next.get_or_insert(found_head);
            }
            if row.is_none_or(|row| found_row < row) {
                previous = Some(found_head);
            }
        }
        Ok(if forward {
            next.or(first)
        } else {
            previous.or(last)
        })
    }
}

impl DiffIndex {
    fn from_raw(raw: &str) -> (Self, Vec<Hunk>) {
        let mut offset = 0;
        let rows = raw
            .split_inclusive('\n')
            .enumerate()
            .map(|(index, line)| {
                let bytes = offset..offset + line.len();
                offset += line.len();
                Row {
                    bytes,
                    file: None,
                    patch_row: Some(PatchRow(index)),
                    old_line: None,
                    new_line: None,
                    patch_new_line: None,
                    source_line: None,
                    kind: None,
                    hunk: None,
                    block: None,
                }
            })
            .collect::<Vec<_>>();
        let mut index = Self {
            rows,
            selectable: Vec::new(),
            blocks: Vec::new(),
        };
        let mut hunks = Vec::new();
        if let Ok(patch) = RawPatch::parse(raw) {
            for (id, hunk) in patch.hunks().enumerate() {
                hunks.push(index.index_hunk(id, hunk));
            }
        }
        index.selectable = index
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.is_selectable())
            .map(|(row, _)| SelectableRow(row))
            .collect();

        (index, hunks)
    }

    fn index_hunk(&mut self, index: usize, hunk: &zess_git::patch::Hunk<'_>) -> Hunk {
        let (mut old, mut new) = (hunk.old_start, hunk.new_start);
        self.rows[hunk.row.0].hunk = Some(index);
        let mut block = None;
        for line in &hunk.lines {
            let row = &mut self.rows[line.row.0];
            row.kind = Some(line.kind);
            row.hunk = Some(index);
            let (old_line, new_line) = match line.kind {
                LineKind::Context => {
                    block = None;
                    (Some(old), Some(new))
                }
                LineKind::Deletion => (Some(old), None),
                LineKind::Addition => (None, Some(new)),
                LineKind::NoNewline => continue,
            };
            row.old_line = old_line;
            row.new_line = new_line;
            row.patch_new_line = Some(new);
            row.source_line = Some(new.saturating_sub(1));
            if matches!(line.kind, LineKind::Addition | LineKind::Deletion) {
                let index = *block.get_or_insert_with(|| {
                    self.blocks.push(line.row.0..=line.row.0);
                    self.blocks.len() - 1
                });
                row.block = Some(index);
                let start = *self.blocks[index].start();
                self.blocks[index] = start..=line.row.0;
            }
            old += usize::from(old_line.is_some());
            new += usize::from(new_line.is_some());
        }
        let old_len = old - hunk.old_start;
        let new_len = new - hunk.new_start;
        Hunk {
            file: None,
            old_start: if old_len == 0 {
                hunk.old_start
            } else {
                hunk.old_start.saturating_sub(1)
            },
            old_len,
            new_start: if new_len == 0 {
                hunk.new_start
            } else {
                hunk.new_start.saturating_sub(1)
            },
            new_len,
        }
    }

    pub fn initial_selection(&self) -> Selection {
        let head = self
            .blocks
            .first()
            .and_then(|block| self.selectable_at(*block.start()))
            .or_else(|| self.selectable.first().copied());
        if self.blocks.is_empty() {
            Selection::Line { head }
        } else {
            Selection::Block { head }
        }
    }

    fn selectable_at(&self, row: usize) -> Option<SelectableRow> {
        self.rows
            .get(row)
            .filter(|row| row.is_selectable())
            .map(|_| SelectableRow(row))
    }

    fn nearest(&self, row: usize) -> Option<SelectableRow> {
        self.selectable
            .iter()
            .min_by_key(|head| head.0.abs_diff(row))
            .copied()
    }
}

struct Hunk {
    file: Option<FileIndex>,
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
}

pub struct Row {
    bytes: Range<usize>,
    file: Option<FileIndex>,
    pub patch_row: Option<PatchRow>,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    patch_new_line: Option<usize>,
    pub source_line: Option<usize>,
    pub kind: Option<LineKind>,
    pub hunk: Option<usize>,
    pub block: Option<usize>,
}

impl Row {
    fn is_baseline(&self, side: Option<zess_protocol::workspace_view::SectionSource>) -> bool {
        self.new_line.is_none()
            || side == Some(zess_protocol::workspace_view::SectionSource::Baseline)
    }

    const fn is_selectable(&self) -> bool {
        matches!(
            self.kind,
            Some(LineKind::Context | LineKind::Addition | LineKind::Deletion)
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SelectableRow(usize);

#[derive(Clone, PartialEq)]
pub enum Selection {
    Block {
        head: Option<SelectableRow>,
    },
    Line {
        head: Option<SelectableRow>,
    },
    Range {
        anchor: SelectableRow,
        head: SelectableRow,
    },
}

impl Default for Selection {
    fn default() -> Self {
        Self::Block { head: None }
    }
}

impl Selection {
    const fn head(&self) -> Option<SelectableRow> {
        match *self {
            Self::Block { head } | Self::Line { head } => head,
            Self::Range { head, .. } => Some(head),
        }
    }

    pub fn row(&self) -> Option<usize> {
        self.head().map(|head| head.0)
    }

    pub const fn set_head(&mut self, head: Option<SelectableRow>) {
        *self = match *self {
            Self::Block { .. } => Self::Block { head },
            Self::Line { .. } => Self::Line { head },
            Self::Range { anchor, .. } => match head {
                Some(head) => Self::Range { anchor, head },
                None => Self::Line { head: None },
            },
        };
    }

    /// Display bounds for scrolling; use `contains` for exact membership.
    pub fn rows(&self, diff: &DiffIndex) -> Option<RangeInclusive<usize>> {
        let row = self.row()?;
        Some(match *self {
            Self::Block { .. } => diff.rows[row]
                .block
                .map(|block| diff.blocks[block].clone())
                .unwrap_or(row..=row),
            Self::Line { .. } => row..=row,
            Self::Range { anchor, .. } => anchor.0.min(row)..=anchor.0.max(row),
        })
    }

    pub fn contains(&self, diff: &DiffIndex, row: usize) -> bool {
        if diff.selectable_at(row).is_none() {
            return false;
        }
        if matches!(self, Self::Block { .. })
            && let Some(block) = self.row().and_then(|head| diff.rows[head].block)
        {
            return diff.rows[row].block == Some(block);
        }
        self.rows(diff).is_some_and(|range| range.contains(&row))
    }

    pub fn patch_rows(&self, diff: &DiffIndex) -> Option<RangeInclusive<PatchRow>> {
        let range = self.rows(diff)?;
        Some(diff.rows[*range.start()].patch_row?..=diff.rows[*range.end()].patch_row?)
    }

    pub fn select_at(&mut self, diff: &DiffIndex, row: usize, extend: bool) -> bool {
        let Some(head) = diff.selectable_at(row) else {
            return false;
        };
        if extend {
            *self = Self::Range {
                anchor: match *self {
                    Self::Range { anchor, .. } => anchor,
                    _ => self.head().unwrap_or(head),
                },
                head,
            };
        } else if matches!(self, Self::Range { .. }) {
            *self = Self::Line { head: Some(head) };
        } else {
            self.set_head(Some(head));
            if matches!(self, Self::Block { .. }) && diff.rows[head.0].block.is_none() {
                self.select_nearest_block(diff);
            }
        }
        true
    }

    pub fn move_by(&mut self, diff: &DiffIndex, forward: bool, force_block: bool) {
        let Some(row) = self.row() else {
            self.set_head(diff.initial_selection().head());
            return;
        };
        if matches!(self, Self::Block { .. }) || force_block {
            let target = if let Some(current) = diff.rows[row].block {
                if forward {
                    diff.blocks.get(current + 1)
                } else {
                    current
                        .checked_sub(1)
                        .and_then(|block| diff.blocks.get(block))
                }
            } else if forward {
                diff.blocks.iter().find(|block| *block.start() > row)
            } else {
                diff.blocks.iter().rev().find(|block| *block.start() < row)
            };
            if let Some(block) = target {
                self.set_head(diff.selectable_at(*block.start()));
            }
        } else {
            self.move_by_lines(diff, if forward { 1 } else { -1 });
        }
    }

    pub fn move_hunk(&mut self, diff: &DiffIndex, motion: zess_plugin::HunkMotion, count: usize) {
        if motion.is_edge() {
            let block = if motion.forward() {
                diff.blocks.first()
            } else {
                diff.blocks.last()
            };
            if let Some(block) = block {
                self.set_head(diff.selectable_at(*block.start()));
            }
            return;
        }
        for _ in 0..count {
            let before = self.row();
            self.move_by(diff, motion.forward(), true);
            if self.row() == before {
                break;
            }
        }
    }

    pub fn move_by_lines(&mut self, diff: &DiffIndex, amount: isize) {
        let Some(row) = self.row() else {
            self.set_head(diff.initial_selection().head());
            return;
        };
        let index = diff.selectable.partition_point(|head| head.0 < row);
        self.set_head(
            diff.selectable
                .get(
                    index
                        .saturating_add_signed(amount)
                        .min(diff.selectable.len().saturating_sub(1)),
                )
                .copied(),
        );
    }

    pub fn move_to(&mut self, diff: &DiffIndex, row: usize) {
        self.set_head(if matches!(self, Self::Block { .. }) {
            diff.selectable_at(row)
                .filter(|head| diff.rows[head.0].block.is_some())
                .or_else(|| {
                    diff.blocks
                        .iter()
                        .find(|block| *block.end() >= row)
                        .or_else(|| diff.blocks.last())
                        .and_then(|block| diff.selectable_at(*block.start()))
                        .or_else(|| diff.nearest(row))
                })
        } else {
            diff.nearest(row)
        });
    }

    pub fn move_to_edge(&mut self, diff: &DiffIndex, forward: bool, count: Option<usize>) {
        let row = if let Some(count) = count {
            diff.selectable
                .get(
                    count
                        .saturating_sub(1)
                        .min(diff.selectable.len().saturating_sub(1)),
                )
                .map_or(0, |head| head.0)
        } else if forward {
            usize::MAX
        } else {
            0
        };
        self.move_to(diff, row);
    }

    pub fn focus_visible(&mut self, diff: &DiffIndex, visible: Range<usize>) {
        if self.row().is_some_and(|row| visible.contains(&row)) {
            return;
        }
        self.set_head(
            diff.selectable
                .iter()
                .find(|head| visible.contains(&head.0) && diff.rows[head.0].block.is_some())
                .copied()
                .or_else(|| {
                    let middle = visible.start + visible.len() / 2;
                    diff.selectable
                        .iter()
                        .filter(|head| visible.contains(&head.0))
                        .min_by_key(|head| head.0.abs_diff(middle))
                        .copied()
                }),
        );
    }

    pub fn select_block(&mut self, diff: &DiffIndex) {
        let head = if self.row().is_none_or(|row| diff.rows[row].block.is_none()) {
            diff.blocks
                .first()
                .and_then(|block| diff.selectable_at(*block.start()))
                .or_else(|| diff.selectable.first().copied())
        } else {
            self.head()
        };
        *self = Self::Block { head };
    }

    pub const fn toggle_range(&mut self) {
        if let Some(head) = self.head() {
            *self = match self {
                Self::Range { .. } => Self::Line { head: Some(head) },
                _ => Self::Range { anchor: head, head },
            };
        }
    }

    pub const fn cancel_range(&mut self) -> bool {
        let Self::Range { head, .. } = *self else {
            return false;
        };
        *self = Self::Line { head: Some(head) };
        true
    }

    pub fn reconcile(&mut self, old: &Diff, new: &Diff) {
        if matches!(self, Self::Line { head: None }) && !old.index.selectable.is_empty() {
            return;
        }
        if let Self::Range { anchor, head } = *self {
            *self =
                Self::restore_range(old, new, anchor, head).unwrap_or(Self::Line { head: None });
            return;
        }
        let head = self.row().and_then(|row| new.matching_row(old, row));
        if head.is_none() && old.raw == new.raw && self.row().is_some() {
            *self = Self::Line { head: None };
            return;
        }
        let head = head
            .map(SelectableRow)
            .or_else(|| {
                self.row()
                    .and_then(|row| Self::nearest_after_refresh(old, new, row))
            })
            .or_else(|| new.index.initial_selection().head());
        self.set_head(head);
        if matches!(self, Self::Block { .. })
            && self
                .row()
                .is_some_and(|row| new.index.rows[row].block.is_none())
        {
            self.select_nearest_block(&new.index);
        }
    }

    fn restore_range(
        old: &Diff,
        new: &Diff,
        anchor: SelectableRow,
        head: SelectableRow,
    ) -> Option<Self> {
        let start = anchor.0.min(head.0);
        let end = anchor.0.max(head.0);
        let first = new.matching_row(old, start)?;
        let mut candidates = new.index.selectable.iter().skip_while(|row| row.0 < first);
        let mut last = first;
        // Every row in the restored range must have been selected before the refresh.
        for row in (start..=end).filter(|&row| old.index.rows[row].is_selectable()) {
            last = candidates.next()?.0;
            if !new.same_source_row(last, old, row) {
                return None;
            }
        }
        let (anchor, head) = if anchor.0 <= head.0 {
            (first, last)
        } else {
            (last, first)
        };
        Some(Self::Range {
            anchor: SelectableRow(anchor),
            head: SelectableRow(head),
        })
    }

    fn nearest_after_refresh(old: &Diff, new: &Diff, raw: usize) -> Option<SelectableRow> {
        let target = old.file_at(raw).map(|file| &file.target);
        let same_file = |row| new.file_at(row).map(|file| &file.target) == target;
        if let Some(&head) = new
            .index
            .selectable
            .iter()
            .find(|head| new.same_position(head.0, old, raw))
        {
            return Some(head);
        }
        if old.index.rows[raw].block.is_some()
            && let Some(block) = new
                .index
                .blocks
                .iter()
                .filter(|block| same_file(*block.start()))
                .min_by_key(|block| block.start().abs_diff(raw))
        {
            return new.index.selectable_at(*block.start());
        }
        new.index
            .selectable
            .iter()
            .filter(|row| same_file(row.0))
            .min_by_key(|row| row.0.abs_diff(raw))
            .copied()
    }

    fn select_nearest_block(&mut self, diff: &DiffIndex) {
        if let Some(row) = self.row()
            && let Some(block) = diff
                .blocks
                .iter()
                .min_by_key(|block| block.start().abs_diff(row))
        {
            self.set_head(diff.selectable_at(*block.start()));
        }
    }

    pub fn toggle(&mut self, diff: &DiffIndex) {
        let head = self.head();
        *self = if matches!(self, Self::Block { .. }) {
            Self::Line { head }
        } else {
            Self::Block { head }
        };
        if matches!(self, Self::Block { .. })
            && self.row().is_some_and(|row| diff.rows[row].block.is_none())
        {
            self.select_nearest_block(diff);
        }
    }
}
