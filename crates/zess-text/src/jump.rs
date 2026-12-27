use super::{
    RopeSlice, ScrollMode, Selection, TextBuffer, TextCommand, TextView, TrackedSelection,
    wrap::Viewport,
};

#[derive(Clone)]
pub(super) struct TextPosition {
    pub(super) selection: Selection,
    top: usize,
    horizontal_scroll: usize,
    scroll_mode: ScrollMode,
}

impl TextView {
    pub(super) fn position(&self, slice: RopeSlice<'_>) -> TextPosition {
        let top = self
            .wrapped
            .as_ref()
            .and_then(Viewport::anchor)
            .filter(|&pos| pos <= slice.len_chars() && slice.char_to_line(pos) == self.scroll)
            .unwrap_or_else(|| slice.line_to_char(self.scroll.min(slice.len_lines() - 1)));
        TextPosition {
            selection: self.selection.clone(),
            top,
            horizontal_scroll: self.horizontal_scroll,
            scroll_mode: self.scroll_mode,
        }
    }

    pub(super) fn restore_position(&mut self, slice: RopeSlice<'_>, position: TextPosition) {
        let top = position.top.min(slice.len_chars());
        self.selection = position.selection;
        self.scroll = slice.char_to_line(top);
        self.wrapped = Some(Viewport::Restored(Some(top)));
        self.horizontal_scroll = position.horizontal_scroll;
        self.horizontal_layout = None;
        self.scroll_mode = position.scroll_mode;
    }

    pub(super) fn jump_to(&mut self, selection: Selection) -> bool {
        if self.selection == selection {
            return false;
        }
        self.selection = selection;
        self.scroll_mode = ScrollMode::FollowSelection;
        true
    }
}

impl TextCommand {
    pub const fn starts_jump(self) -> bool {
        matches!(
            self,
            Self::GotoFileStart
                | Self::GotoFileEnd
                | Self::SearchNext
                | Self::SearchPrevious
                | Self::SearchForward
                | Self::SearchBackward
        )
    }
}

pub struct TrackedJump {
    selection: TrackedSelection,
    top: TrackedSelection,
    horizontal_scroll: usize,
    scroll_mode: ScrollMode,
}

// Changing how the next layout follows the cursor does not itself create a jump.
impl PartialEq for TrackedJump {
    fn eq(&self, other: &Self) -> bool {
        self.selection == other.selection
            && self.top == other.top
            && self.horizontal_scroll == other.horizontal_scroll
    }
}

impl TextBuffer {
    pub fn track_jump(&mut self, id: u64) -> TrackedJump {
        self.ensure_view(id);
        let position = self.views[&id].position(self.rope.slice(..));
        TrackedJump {
            selection: self.track_selection(position.selection),
            top: self.track_selection(Selection::point(position.top)),
            horizontal_scroll: position.horizontal_scroll,
            scroll_mode: position.scroll_mode,
        }
    }

    pub fn restore_jump(&mut self, id: u64, jump: &TrackedJump) {
        self.ensure_view(id);
        self.commit_group();
        let slice = self.rope.slice(..);
        let selection = jump
            .selection
            .selection()
            .transform(|mut range| {
                range.head = range.head.min(slice.len_chars());
                range.anchor = range.anchor.min(slice.len_chars());
                range
            })
            .ensure_invariants(slice);
        let view = self.views.get_mut(&id).unwrap();
        view.cancel_pending_input(slice);
        view.restore_position(
            slice,
            TextPosition {
                selection,
                top: jump.top.selection().primary().from(),
                horizontal_scroll: jump.horizontal_scroll,
                scroll_mode: jump.scroll_mode,
            },
        );
        self.refresh_cursors();
    }
}
