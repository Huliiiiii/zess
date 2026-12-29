use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_filter::{Case, CompileError, Filter, Query, QueryKind};
use zess_plugin::{
    CommandContext, IdentityRegistry, KeyScopeId, ModeId, command_menu::CompletionDirection,
};
use zess_ui::{Frame, KeyLabel, MouseEvent, MouseKind, SELECTION_STYLE, fit_matches};

use super::{Bindings, PromptEvent};
use crate::terminal_frame::sanitize;

pub(crate) struct PickerItem {
    pub(crate) title: String,
    pub(crate) category: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) preferred: bool,
}

impl PickerItem {
    fn matches(&self, filter: &Filter) -> bool {
        !self.title.trim().is_empty()
            && [
                Some(self.title.as_str()),
                self.category.as_deref(),
                self.source.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|text| filter.is_match(text))
    }

    fn label(&self, show_source: bool) -> String {
        let mut label = sanitize(&self.title).into_owned();
        if self.preferred {
            label.push_str(" ★");
        }
        let source = if show_source {
            self.source.as_deref()
        } else {
            None
        };
        for field in [self.category.as_deref(), source].into_iter().flatten() {
            label.push_str(" · ");
            label.push_str(&sanitize(field));
        }
        label
    }
}

pub(super) struct Picker {
    title: String,
    items: Vec<PickerItem>,
    pub(super) kind: QueryKind,
    matches: Vec<usize>,
    selected: usize,
    scroll: Option<usize>,
}

impl Picker {
    pub(super) fn new(title: String, items: Vec<PickerItem>) -> Self {
        Self {
            title,
            matches: Self::matching_indices(&items, &Filter::default()),
            items,
            kind: QueryKind::Plain,
            selected: 0,
            scroll: None,
        }
    }

    fn matching_indices(items: &[PickerItem], filter: &Filter) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| item.matches(filter).then_some(index))
            .collect()
    }

    pub(super) fn selection(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }

    pub(super) fn filter(&mut self, text: &str) -> Result<(), CompileError> {
        let previous = self.selection();
        self.scroll = None;
        let query = Query {
            kind: self.kind,
            text: text.into(),
        };
        let filter = Filter::compile(&query, Case::Insensitive);
        self.matches = match &filter {
            Ok(filter) => Self::matching_indices(&self.items, filter),
            Err(_) => Vec::new(),
        };
        self.selected = previous
            .and_then(|index| self.matches.binary_search(&index).ok())
            .unwrap_or(0);
        filter.map(|_| ())
    }

    pub(super) const fn navigate(&mut self, direction: CompletionDirection) {
        let count = self.matches.len();
        if count == 0 {
            return;
        }
        self.selected = match direction {
            CompletionDirection::Previous | CompletionDirection::Up => {
                (self.selected + count - 1) % count
            }
            CompletionDirection::Next | CompletionDirection::Down => (self.selected + 1) % count,
        };
        self.scroll = None;
    }

    fn layout(&self, width: u16, height: u16) -> Layout {
        let width = usize::from(width);
        let body = usize::from(height.saturating_sub(1));
        let top = usize::from(body > 1);
        let capacity = body - top;
        let show_source = self
            .items
            .windows(2)
            .any(|pair| pair[0].source != pair[1].source);
        let mut rows = Vec::new();
        if width > 0 && capacity > 0 {
            for (position, &index) in self.matches.iter().enumerate() {
                let label = self.items[index].label(show_source);
                wrap(&mut rows, position, &label, width);
            }
        }

        let start = rows.partition_point(|row| row.position < self.selected);
        let end = rows.partition_point(|row| row.position <= self.selected);
        let first = self
            .scroll
            .filter(|&first| first < end && first + capacity > start)
            .unwrap_or_else(|| end.saturating_sub(capacity).min(start))
            .min(rows.len().saturating_sub(capacity));
        let visible = first..(first + capacity).min(rows.len());
        Layout { rows, visible, top }
    }

    pub(super) fn mouse(
        &mut self,
        event: &MouseEvent,
        width: u16,
        height: u16,
        scroll_lines: usize,
    ) -> Option<PromptEvent> {
        if event.column >= width || event.row >= height.saturating_sub(1) {
            return None;
        }
        let layout = self.layout(width, height);
        let visible = layout.visible;
        match event.kind {
            MouseKind::Press | MouseKind::DoubleClick => {
                let offset = usize::from(event.row).checked_sub(layout.top)?;
                let row = layout.rows[visible.clone()].get(offset)?;
                if usize::from(event.column) >= row.text.trim_end().width() {
                    return None;
                }
                self.selected = row.position;
                self.scroll = Some(visible.start);
                (event.kind == MouseKind::DoubleClick).then_some(PromptEvent::Submit)
            }
            MouseKind::ScrollDown | MouseKind::ScrollUp if !visible.is_empty() => {
                let first = if event.kind == MouseKind::ScrollUp {
                    visible.start.saturating_sub(scroll_lines)
                } else {
                    visible
                        .start
                        .saturating_add(scroll_lines)
                        .min(layout.rows.len() - visible.len())
                };
                self.scroll = Some(first);
                self.selected = self.selected.clamp(
                    layout.rows[first].position,
                    layout.rows[first + visible.len() - 1].position,
                );
                None
            }
            _ => None,
        }
    }

    pub(super) fn render(&self, frame: &mut Frame, bindings: &Bindings) {
        let layout = self.layout(frame.width, frame.height);
        let width = usize::from(frame.width);
        let rows = &layout.rows[layout.visible];
        let mut body = frame.rows.as_mut_slice();
        if layout.top > 0 {
            let current = if self.matches.is_empty() {
                0
            } else {
                self.selected + 1
            };
            let count = format!("{current}/{}", self.matches.len());
            let mut hints = Self::hints(bindings);
            let first = hints.iter().find(|hint| hint.width() <= width);
            let summary_width = count.width() + first.map_or(0, |hint| hint.width() + 1);
            if summary_width <= width {
                hints.insert(0, count);
                if self.title.width() + 1 + summary_width <= width {
                    hints.insert(0, self.title.clone());
                }
            }
            let heading = fit_hints(&hints, width);
            body[0].spans = fit_matches(&heading, "ui.heading", width, &[]);
            body = &mut body[1..];
        }
        for (offset, row) in body.iter_mut().enumerate() {
            row.spans = if let Some(line) = rows.get(offset) {
                let style = if self.selected == line.position {
                    SELECTION_STYLE
                } else {
                    "popup"
                };
                fit_matches(&line.text, style, width, &[])
            } else if offset == 0 && self.matches.is_empty() {
                fit_matches("No matches", "status", width, &[])
            } else {
                Vec::new()
            };
        }
    }

    pub(super) fn scopes(identities: &IdentityRegistry) -> Vec<KeyScopeId> {
        vec![
            identities.intern_scope("global"),
            identities.intern_scope("lsp-code-action-picker"),
        ]
    }

    fn hints(bindings: &Bindings) -> Vec<String> {
        let scopes = Self::scopes(bindings.keymap.identities());
        let keys = bindings
            .keymap
            .effective_bindings_ids(&scopes, ModeId::PROMPT);
        let context = CommandContext {
            scopes: &scopes,
            ..CommandContext::default()
        };
        let labels = [
            ("help", "help"),
            ("prompt.submit", "run"),
            ("prompt.cancel", "exit"),
        ];
        labels
            .iter()
            .filter_map(|&(command, label)| {
                let key = bindings.command_key(&keys, context, command)?;
                Some(format!("{} {label}", KeyLabel(&sanitize(&key))))
            })
            .collect()
    }
}

fn fit_hints(hints: &[String], mut remaining: usize) -> String {
    let mut visible = Vec::new();
    for hint in hints {
        let cells = hint.width() + usize::from(!visible.is_empty());
        if cells <= remaining {
            remaining -= cells;
            visible.push(hint.as_str());
        }
    }
    let gap = if remaining >= visible.len().saturating_sub(1) {
        "  "
    } else {
        " "
    };
    visible.join(gap)
}

struct Layout {
    rows: Vec<Row>,
    visible: Range<usize>,
    top: usize,
}

struct Row {
    position: usize,
    text: String,
}

fn wrap(rows: &mut Vec<Row>, position: usize, label: &str, width: usize) {
    let mut text = String::new();
    let mut used = 0;
    for glyph in label.graphemes(true) {
        let cells = glyph.width();
        if used > 0 && used + cells > width {
            rows.push(Row { position, text });
            let indent = if width >= 6 { "  " } else { "" };
            text = indent.into();
            used = indent.len();
        }
        if cells > width {
            text.push('…');
            used += 1;
        } else {
            text.push_str(glyph);
            used += cells;
        }
    }
    rows.push(Row { position, text });
}
