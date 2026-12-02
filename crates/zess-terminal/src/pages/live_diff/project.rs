use super::*;

#[derive(Clone, Copy)]
struct SectionRow {
    original: Option<usize>,
    current: Option<usize>,
    changed: bool,
}

impl SectionRow {
    fn at(changes: &[AlignedChange], row: usize, layout: Layout) -> Self {
        if matches!(layout, Layout::Unified) {
            let row = UnifiedRow::at(changes, row);
            return Self {
                original: row.original(),
                current: row.current(),
                changed: !matches!(
                    row,
                    UnifiedRow::Current {
                        original: Some(_),
                        ..
                    }
                ),
            };
        }
        let next = changes.partition_point(|change| change.split.end <= row);
        if let Some(change) = changes.get(next)
            && change.split.contains(&row)
        {
            let offset = row - change.split.start;
            return Self {
                original: change.lines.original.clone().nth(offset),
                current: change.lines.modified.clone().nth(offset),
                changed: true,
            };
        }
        let (original, current, end) = next.checked_sub(1).map_or((0, 0, 0), |i| {
            let change = &changes[i];
            (
                change.lines.original.end,
                change.lines.modified.end,
                change.split.end,
            )
        });
        let offset = row - end;
        Self {
            original: Some(original + offset),
            current: Some(current + offset),
            changed: false,
        }
    }
}

impl Layout {
    pub(crate) fn toggle(&mut self) {
        *self = match self {
            Self::Unified => Self::Split,
            Self::Split => Self::Unified,
        };
    }

    pub(crate) const fn at_width(self, width: usize) -> Self {
        if width < 24 { Self::Unified } else { self }
    }
}

fn section_source_row(
    changes: &[AlignedChange],
    layout: Layout,
    line: usize,
    baseline: bool,
) -> usize {
    if matches!(layout, Layout::Unified) {
        return display_row(changes, line, baseline);
    }
    let source = |change: &AlignedChange| {
        if baseline {
            change.lines.original.clone()
        } else {
            change.lines.modified.clone()
        }
    };
    let next = changes.partition_point(|change| source(change).end <= line);
    if let Some(change) = changes.get(next)
        && source(change).contains(&line)
    {
        let offset = line - source(change).start;
        return change.split.start + offset;
    }
    next.checked_sub(1).map_or(line, |i| {
        let change = &changes[i];
        let offset = line - source(change).end;
        change.split.end + offset
    })
}

fn section_cursor(
    rendered: &RenderResult,
    area: PreviewArea,
    gutter: usize,
    rows: &[SectionRow],
    source: impl Fn(&SectionRow) -> Option<usize>,
) -> Option<(u16, u16)> {
    let (x, y) = rendered.cursor?;
    let line = rendered.scroll + usize::from(y);
    let row = rows.iter().position(|row| source(row) == Some(line))?;
    Some((
        u16::try_from(area.x + gutter + usize::from(x)).ok()?,
        u16::try_from(area.y + row).ok()?,
    ))
}

impl Editor {
    pub(crate) fn section_layout_ready(&self, documents: &Documents) -> bool {
        documents
            .text(self.pane.buffer_id)
            .is_some_and(|document| self.compared_version == Some(document.version()))
    }

    fn section_changes(&self, documents: &Documents) -> &[AlignedChange] {
        if self.section_layout_ready(documents) {
            &self.changes
        } else {
            &[]
        }
    }

    pub(crate) fn section_len(&self, documents: &Documents, layout: Layout) -> usize {
        let current = documents.line_count(self.pane.buffer_id).unwrap_or(1);
        let offset = self.section_changes(documents).last().map_or(0, |change| {
            let end = match layout {
                Layout::Split => change.split.end,
                Layout::Unified => change.display.end,
            };
            end - change.lines.modified.end
        });
        current + offset
    }

    pub(crate) fn section_cursor(&self, documents: &Documents, layout: Layout) -> usize {
        let baseline = self.baseline_focused;
        let line = if baseline {
            self.index.view(BASELINE_VIEW).cursor().0
        } else {
            documents
                .position(self.pane.buffer_id, self.pane.view_id)
                .unwrap_or_default()
                .0
        };
        section_source_row(self.section_changes(documents), layout, line, baseline)
    }

    pub(crate) fn at_section_edge(&self, documents: &Documents, down: bool) -> bool {
        let (mode, row, lines) = if self.baseline_focused {
            let view = self.index.view(BASELINE_VIEW);
            (view.mode(), view.cursor().0, self.index.line_count())
        } else {
            let pane = self.pane;
            let Some((row, _)) = documents.position(pane.buffer_id, pane.view_id) else {
                return false;
            };
            let Some(lines) = documents.line_count(pane.buffer_id) else {
                return false;
            };
            (
                documents
                    .mode(pane.buffer_id, pane.view_id)
                    .unwrap_or("normal"),
                row,
                lines,
            )
        };
        mode == "normal" && if down { row + 1 >= lines } else { row == 0 }
    }

    pub(crate) fn goto_section_row(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        row: usize,
        baseline: bool,
    ) {
        let row = row.min(self.section_len(documents, layout).saturating_sub(1));
        let changes = self.section_changes(documents);
        let entry = SectionRow::at(changes, row, layout);
        let line = if baseline {
            entry.original
        } else {
            entry.current
        }
        .unwrap_or_else(|| {
            // An aligned row can belong solely to the other source.
            let next = changes.partition_point(|change| match layout {
                Layout::Split => change.split.end <= row,
                Layout::Unified => change.display.end <= row,
            });
            let change = &changes[next];
            if baseline {
                change.lines.original.end
            } else if matches!(layout, Layout::Split) {
                change.lines.modified.end
            } else {
                change.lines.modified.start
            }
        });
        if baseline {
            if !self.baseline_focused || self.index.view(BASELINE_VIEW).cursor().0 != line {
                self.index.goto_line(BASELINE_VIEW, line);
            }
            self.baseline_focused = true;
            return;
        }
        let pane = self.pane;
        if self.baseline_focused {
            self.index.cancel_pending_command(BASELINE_VIEW);
            self.baseline_focused = false;
        } else if documents
            .position(pane.buffer_id, pane.view_id)
            .is_some_and(|(row, _)| row == line)
        {
            return;
        }
        let _ = documents.edit(pane.buffer_id, pane.view_id, |text| {
            text.goto_line(pane.view_id, line);
            Ok(TextEffect::default())
        });
    }

    pub(crate) fn goto_section_source_line(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        line: usize,
    ) {
        let row = section_source_row(self.section_changes(documents), layout, line, false);
        self.goto_section_row(documents, layout, row, false);
    }

    pub(crate) const fn clear_section_hit(&mut self) {
        self.worktree.area = None;
        self.baseline_hit.area = None;
    }

    pub(crate) fn render_section(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        documents: &mut Documents,
        layout: Layout,
        start: usize,
        focused: bool,
        loading: &str,
    ) {
        let pane = self.pane;
        let Some(current_lines) = documents.line_count(pane.buffer_id) else {
            if !loading.is_empty() {
                put_rows(frame, area, vec![header(loading, area.width)]);
            }
            return;
        };
        let split = matches!(layout, Layout::Split);
        let (old_area, current_area) = if split {
            area.split_preview()
        } else {
            (area, area)
        };
        let changes = self.section_changes(documents);
        let rows: Vec<_> = (start..start + area.height)
            .map(|row| SectionRow::at(changes, row, layout))
            .collect();
        let old_lines = self.index.line_count();
        let old_gutter = gutter_width(
            if split {
                old_lines
            } else {
                old_lines.max(current_lines)
            },
            old_area.width,
        );
        let current_gutter = gutter_width(
            if split {
                current_lines
            } else {
                old_lines.max(current_lines)
            },
            current_area.width,
        );
        let original = visible_source_lines(rows.iter().filter_map(|row| row.original));
        let modified = visible_source_lines(rows.iter().filter_map(|row| row.current));
        let mut old = Some(self.index.render_at(
            BASELINE_VIEW,
            old_area.width - old_gutter,
            original.len(),
            original.start,
            focused && self.baseline_focused,
        ));
        let mut current = documents.render_at(
            pane,
            current_area.width - current_gutter,
            modified.len(),
            modified.start,
            focused && !self.baseline_focused,
        );
        if focused {
            let (text, view_id) = if self.baseline_focused {
                frame.cursor = old.as_ref().and_then(|render| {
                    section_cursor(render, old_area, old_gutter, &rows, |row| row.original)
                });
                (&self.index, BASELINE_VIEW)
            } else {
                frame.cursor = current.as_ref().and_then(|render| {
                    section_cursor(render, current_area, current_gutter, &rows, |row| {
                        row.current
                    })
                });
                (documents.text(pane.buffer_id).unwrap(), pane.view_id)
            };
            frame.cursor_shape = CursorShape::for_mode(text.view(view_id).mode());
            frame.prompt = text.pending_input(view_id);
        }
        self.baseline_hit.area = Some(old_area);
        self.baseline_hit.gutter = old_gutter;
        self.baseline_hit.header_rows = 0;
        self.baseline_hit.positions.clear();
        self.worktree.area = Some(current_area);
        self.worktree.gutter = current_gutter;
        self.worktree.header_rows = 0;
        self.worktree.positions.clear();
        self.unified = (!split).then(|| UnifiedViewport {
            scroll: start,
            cursor: Some((
                self.baseline_focused,
                self.section_cursor(documents, layout),
            )),
            rows: (start..start + area.height)
                .map(|row| UnifiedRow::at(self.section_changes(documents), row))
                .collect(),
        });

        let mut old_rows = Vec::new();
        let mut current_rows = Vec::new();
        for row in rows {
            let (old_line, mut old_hit) = rendered_row(&mut old, row.original).unzip();
            let (current_line, mut current_hit) = rendered_row(&mut current, row.current).unzip();
            let mut before = old_line.unwrap_or_default();
            let mut after = current_line.unwrap_or_default();
            if let Some(line) = row.original {
                render_line(
                    &mut before,
                    line,
                    old_area.width,
                    old_gutter,
                    row.changed.then_some(ChangedLine::Deleted),
                );
            }
            if let Some(line) = row.current {
                render_line(
                    &mut after,
                    line,
                    current_area.width,
                    current_gutter,
                    row.changed.then_some(ChangedLine::Added),
                );
            }
            if !split
                && !row.changed
                && let (Some(original), Some(modified), Some(old_hit), Some(current_hit)) =
                    (row.original, row.current, &mut old_hit, &mut current_hit)
            {
                let from = self.index.line_to_char(original);
                let to = documents
                    .text(pane.buffer_id)
                    .unwrap()
                    .line_to_char(modified);
                let (target, source, from, to) = if self.baseline_focused {
                    (current_hit, old_hit, from, to)
                } else {
                    (old_hit, current_hit, to, from)
                };
                target.clear();
                target.extend(source.iter().map(|position| position - from + to));
            }
            self.baseline_hit.positions.push(old_hit);
            self.worktree.positions.push(current_hit);
            if split {
                old_rows.push(before);
                current_rows.push(after);
            } else if row.current.is_none() || (!row.changed && self.baseline_focused) {
                current_rows.push(before);
            } else {
                current_rows.push(after);
            }
        }
        if split {
            put_rows(frame, old_area, old_rows);
        }
        put_rows(frame, current_area, current_rows);
    }
}
