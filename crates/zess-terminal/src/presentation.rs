use serde_json::Value;
use zess_ui::{
    FrameRow, RowColumns, RowStyle, Span, align_row, diff_width_inside_gutters, fit, skip_columns,
};

pub(crate) fn header_style(options: Option<&Value>) -> &str {
    options
        .and_then(|options| options.get("header-style"))
        .and_then(Value::as_str)
        .unwrap_or("ui.heading")
}

pub(crate) fn gutter_width(options: Option<&Value>, digits: usize, width: usize) -> usize {
    if options.and_then(|options| options.get("gutter")) == Some(&Value::Bool(false)) {
        return 0;
    }
    let padding = options
        .and_then(|options| options.get("gutter-left-padding"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let padding = usize::try_from(padding).unwrap_or(usize::MAX).min(width);
    digits
        .saturating_add(padding)
        .saturating_add(1)
        .min(width.saturating_sub(1))
}

pub(crate) struct DiffRowLayout {
    edge_gutters: bool,
    number_width: usize,
    body_width: usize,
}

impl DiffRowLayout {
    pub(crate) fn new(width: usize, options: Option<&Value>, digits: Option<usize>) -> Self {
        let inside = diff_width_inside_gutters(width);
        let number_width = digits.map_or(0, |digits| gutter_width(options, digits, inside));
        Self {
            edge_gutters: inside != width,
            number_width,
            body_width: inside - number_width,
        }
    }

    pub(crate) const fn body_width(&self) -> usize {
        self.body_width
    }

    pub(crate) fn body_start(&self) -> usize {
        usize::from(self.edge_gutters) + self.number_width
    }

    pub(crate) fn render(
        &self,
        mut spans: Vec<Span>,
        fill_style: &str,
        number: Option<usize>,
        horizontal_scroll: usize,
        selected: bool,
    ) -> FrameRow {
        skip_columns(&mut spans, horizontal_scroll);
        let mut spans = align_row(
            spans,
            &[],
            &RowStyle::named(fill_style),
            &RowColumns::default().layout(0, self.body_width),
        );
        if self.number_width > 0 {
            let number = number.map(|number| number.to_string()).unwrap_or_default();
            spans.insert(
                0,
                Span {
                    text: fit(
                        &format!("{number:>digits$} ", digits = self.number_width - 1),
                        self.number_width,
                    ),
                    style: "linenr".into(),
                    base_style: None,
                },
            );
        }
        if self.edge_gutters {
            let marker = |symbol: &str| Span {
                text: if selected { symbol } else { " " }.into(),
                style: if selected { "diff.selection" } else { "" }.into(),
                base_style: None,
            };
            spans.insert(0, marker("▏"));
            spans.push(marker("▕"));
        }
        FrameRow { spans }
    }
}
