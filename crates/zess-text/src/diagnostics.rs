use super::{ScrollMode, Selection, TextBuffer};

#[derive(Clone, Copy)]
pub enum DiagnosticDirection {
    Previous,
    Next,
    First,
    Last,
}

impl DiagnosticDirection {
    pub const ALL: [Self; 4] = [Self::Previous, Self::Next, Self::First, Self::Last];

    pub fn from_command(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|side| side.command() == name)
    }

    pub const fn command(self) -> &'static str {
        match self {
            Self::Previous => "text.goto-prev-diagnostic",
            Self::Next => "text.goto-next-diagnostic",
            Self::First => "text.goto-first-diagnostic",
            Self::Last => "text.goto-last-diagnostic",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Previous => "Go to previous diagnostic",
            Self::Next => "Go to next diagnostic",
            Self::First => "Go to first diagnostic",
            Self::Last => "Go to last diagnostic",
        }
    }
}

impl TextBuffer {
    pub fn goto_diagnostic(
        &mut self,
        view: u64,
        direction: DiagnosticDirection,
        ranges: &[std::ops::Range<usize>],
    ) {
        self.ensure_view(view);
        self.cancel_pending_command(view);
        let text = self.rope.slice(..);
        let cursor = self.views[&view].selection.primary().cursor(text);
        let range = match direction {
            DiagnosticDirection::First => ranges.first(),
            DiagnosticDirection::Last => ranges.last(),
            DiagnosticDirection::Next => ranges.iter().find(|range| range.start > cursor),
            DiagnosticDirection::Previous => ranges.iter().rfind(|range| range.start < cursor),
        };
        let Some(range) =
            range.filter(|range| range.start <= range.end && range.end <= text.len_chars())
        else {
            return;
        };
        let selection = if matches!(direction, DiagnosticDirection::Previous) {
            Selection::single(range.end, range.start)
        } else {
            Selection::single(range.start, range.end)
        };
        let view = self.views.get_mut(&view).unwrap();
        view.selection = selection.ensure_invariants(text);
        view.scroll_mode = ScrollMode::FollowSelection;
        self.refresh_cursors();
    }
}
