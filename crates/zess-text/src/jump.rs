use super::{
    RopeSlice, ScrollIntent, ScrollMode, Selection, TextBuffer, TextCommand, TextView,
    TrackedSelection, wrap::Viewport,
};

#[derive(Clone)]
pub(super) struct TextPosition {
    pub(super) selection: Selection,
    top: usize,
    horizontal_scroll: usize,
    scroll_mode: ScrollMode,
}

impl TextView {
    /// A composite view must reveal this cursor in its own display rows.
    pub const fn jump_pending(&self) -> bool {
        matches!(self.scroll_intent, ScrollIntent::Jump)
    }

    pub(super) const fn take_jump(&mut self) -> bool {
        if !self.jump_pending() {
            return false;
        }
        self.scroll_intent = ScrollIntent::Follow;
        true
    }

    // A projection may paint another excerpt before the jump target. A visible
    // target completes the jump even if another pane owns the terminal cursor.
    pub(super) const fn rendered_cursor(
        &mut self,
        cursor: Option<(u16, u16)>,
        focused: bool,
    ) -> Option<(u16, u16)> {
        if cursor.is_some() {
            self.take_jump();
        }
        if focused { cursor } else { None }
    }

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
            scroll_mode: self.scroll_mode(),
        }
    }

    pub(super) fn restore_position(&mut self, slice: RopeSlice<'_>, position: TextPosition) {
        let top = position.top.min(slice.len_chars());
        self.selection = position.selection;
        self.scroll = slice.char_to_line(top);
        self.wrapped = Some(Viewport::Restored(Some(top)));
        self.horizontal_scroll = position.horizontal_scroll;
        self.horizontal_layout = None;
        self.scroll_intent = position.scroll_mode.into();
    }

    pub(super) fn select_if_changed(&mut self, selection: Selection, intent: ScrollIntent) -> bool {
        if self.selection == selection {
            return false;
        }
        self.selection = selection;
        self.scroll_intent = intent;
        true
    }
}

impl TextCommand {
    pub const fn starts_jump(self) -> bool {
        matches!(
            self,
            Self::GotoSyntaxObject(..)
                | Self::GotoFileStart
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
    /// Reveal the current selection as a jump on the next nonempty layout.
    pub fn reveal_jump(&mut self, id: u64) {
        self.ensure_view(id);
        self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Jump;
    }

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
