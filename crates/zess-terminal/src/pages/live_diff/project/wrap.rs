use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
struct WrapKey {
    layout: Layout,
    widths: [usize; 2],
    versions: [u64; 2],
    tab_widths: [usize; 2],
    compared: bool,
}

struct WrappedPair {
    line: usize,
    rows: Range<usize>,
    // Absolute character offsets of continuation rows, excluding the first row.
    original: Vec<usize>,
    current: Vec<usize>,
}

impl WrappedPair {
    fn starts(&self, source: SectionSource) -> &[usize] {
        match source {
            SectionSource::Baseline => &self.original,
            SectionSource::Current => &self.current,
        }
    }

    const fn extra_rows(&self) -> usize {
        self.rows.end - (self.line + 1)
    }
}

pub(super) struct Wrapping {
    key: WrapKey,
    pub(super) indicator: String,
    pairs: Vec<WrappedPair>,
}

impl Wrapping {
    pub(super) const fn layout(&self) -> Layout {
        self.key.layout
    }
    pub(super) fn height_delta(&self) -> usize {
        self.pairs.last().map_or(0, WrappedPair::extra_rows)
    }

    pub(super) fn screen_row(&self, line: usize) -> usize {
        let end = self.pairs.partition_point(|pair| pair.line < line);
        line + self.pairs[..end].last().map_or(0, WrappedPair::extra_rows)
    }

    fn locate(&self, row: usize) -> (usize, Option<&WrappedPair>) {
        let end = self.pairs.partition_point(|pair| pair.rows.end <= row);
        let line = row - self.pairs[..end].last().map_or(0, WrappedPair::extra_rows);
        if let Some(pair) = self.pairs.get(end).filter(|pair| pair.rows.contains(&row)) {
            (pair.line, Some(pair))
        } else {
            (line, None)
        }
    }

    pub(super) fn line(&self, row: usize) -> usize {
        self.locate(row).0
    }

    pub(super) fn continuation_start(&self, row: usize, source: SectionSource) -> Option<usize> {
        let pair = self.locate(row).1?;
        let index = (row - pair.rows.start).checked_sub(1)?;
        pair.starts(source).get(index).copied()
    }

    pub(super) fn cursor_offset(
        &self,
        row: usize,
        source: SectionSource,
        position: usize,
    ) -> usize {
        self.locate(row).1.map_or(0, |pair| {
            pair.starts(source)
                .partition_point(|&start| start <= position)
        })
    }

    pub(super) fn project(&self, row: usize, entry: &mut SectionRow) {
        let Some(pair) = self.locate(row).1 else {
            return;
        };
        let offset = row - pair.rows.start;
        entry.continuation = offset != 0;
        if offset > pair.original.len() {
            entry.padding = entry
                .original
                .take()
                .map(|line| (SectionSource::Baseline, line));
        }
        if offset > pair.current.len() {
            entry.padding = entry
                .current
                .take()
                .map(|line| (SectionSource::Current, line));
        }
    }

    pub(super) fn fragments(
        &self,
        text: &TextBuffer,
        source: SectionSource,
        first: usize,
        rows: &[Result<SectionRow, usize>],
    ) -> Vec<Range<usize>> {
        rows.iter()
            .enumerate()
            .filter_map(|(offset, entry)| {
                let entry = entry.as_ref().ok()?;
                let line = match source {
                    SectionSource::Baseline => entry.original?,
                    SectionSource::Current => entry.current?,
                };
                let row = first + offset;
                let Some(pair) = self.locate(row).1 else {
                    return Some(text.line_to_char(line)..text.line_to_char(line + 1));
                };
                let starts = pair.starts(source);
                let part = row - pair.rows.start;
                let start = if part == 0 {
                    text.line_to_char(line)
                } else {
                    starts[part - 1]
                };
                let end = starts
                    .get(part)
                    .copied()
                    .unwrap_or_else(|| text.line_to_char(line + 1));
                Some(start..end)
            })
            .collect()
    }
}

impl Editor {
    pub(crate) fn page_row(
        &self,
        documents: &Documents,
        row: usize,
        baseline: bool,
        down: bool,
    ) -> usize {
        let Some(wrap) = self.wrapping(Layout::Split) else {
            return row;
        };
        let Some(pair) = wrap.locate(row).1 else {
            return row;
        };
        let raw = self.section_target_row(documents, Layout::Split, row);
        let mut entry = SectionRow::at(self.section_changes(Layout::Split), raw, Layout::Split);
        wrap.project(row, &mut entry);
        let Some((source, _)) = entry.padding else {
            return row;
        };
        if (source == SectionSource::Baseline) != baseline {
            return row;
        }
        if down && pair.rows.end < self.section_len(documents, Layout::Split) {
            pair.rows.end
        } else {
            pair.rows.start + pair.starts(source).len()
        }
    }

    pub(crate) fn enter_fragment(&mut self, documents: &mut Documents, layout: Layout, row: usize) {
        let Some(pair) = self.wrapping(layout).and_then(|wrap| wrap.locate(row).1) else {
            return;
        };
        let Some((source, position)) = self.section_point(documents) else {
            return;
        };
        let first = self.section_display_row(layout, self.section_cursor_raw(documents, layout));
        if first != pair.rows.start {
            return;
        }
        let starts = pair.starts(source);
        let target = (row - first).min(starts.len());
        if starts.partition_point(|&start| start <= position) == target {
            return;
        }
        let line = self.section_source_cursor(documents);
        let start = target.checked_sub(1).map(|i| starts[i]);
        self.move_section_cursor(documents, source, |text, view| {
            let start = start.unwrap_or_else(|| text.line_to_char(line));
            text.select_at(view, start, false);
        });
    }

    pub(crate) fn layout_section(
        &mut self,
        documents: &Documents,
        area: PreviewArea,
        layout: Layout,
        indicator: Option<&str>,
    ) {
        let Some((current, indicator)) = self.displayed_text(documents).zip(indicator) else {
            self.section_folds.wrapping = None;
            return;
        };
        let original = &self.published.index;
        let columns = Columns::new(
            area,
            layout,
            original.line_count(),
            current.line_count(),
            self.section_logical_len(documents, layout),
        );
        let key = WrapKey {
            layout,
            widths: columns.widths(),
            versions: [original.version(), current.version()],
            tab_widths: [original.tab_width(), current.tab_width()],
            compared: self.has_comparison(),
        };
        if self
            .section_folds
            .wrapping
            .as_ref()
            .is_some_and(|wrap| wrap.key == key && wrap.indicator == indicator)
        {
            return;
        }

        let changes = self.section_changes(layout);
        let mut wrap = Wrapping {
            key,
            indicator: indicator.to_owned(),
            pairs: Vec::new(),
        };
        let prefixes = key
            .widths
            .map(|width| zess_text::wrap_indicator_width(indicator, width));
        let continuations = |text: &TextBuffer, line: Option<usize>, side: usize| {
            line.filter(|&line| line < text.line_count())
                .map_or_else(Vec::new, |line| {
                    text.wrapped_line_starts(line, key.widths[side], prefixes[side])
                        .skip(1)
                        .collect::<Vec<_>>()
                })
        };
        for line in 0..self.section_logical_len(documents, layout) {
            let raw = if key.compared {
                let Ok(raw) = self.section_folds.raw_row(layout, line) else {
                    continue;
                };
                raw
            } else {
                line
            };
            let entry = SectionRow::at(changes, raw, layout);
            let original = continuations(original, entry.original, 0);
            let current = continuations(current, entry.current, 1);
            let extra = original.len().max(current.len());
            if extra > 0 {
                let start = line + wrap.height_delta();
                wrap.pairs.push(WrappedPair {
                    line,
                    rows: start..start + 1 + extra,
                    original,
                    current,
                });
            }
        }
        self.section_folds.wrapping = Some(Rc::new(wrap));
    }
}
