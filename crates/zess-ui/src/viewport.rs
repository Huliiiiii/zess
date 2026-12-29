#[cfg(test)]
mod tests;

pub const fn diff_width_inside_gutters(width: usize) -> usize {
    if width >= 3 { width - 2 } else { width }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollMode {
    FollowSelection,
    UserControlled,
}

#[derive(Clone, Copy)]
pub enum ScrollDirection {
    Up,
    Down,
}

pub struct HalfPageScroll {
    direction: ScrollDirection,
    distance: usize,
    height: usize,
}

impl HalfPageScroll {
    pub fn new(height: usize, count: usize, direction: ScrollDirection) -> Self {
        Self {
            direction,
            distance: (height / 2).max(1).saturating_mul(count),
            height,
        }
    }

    pub const fn distance(&self) -> usize {
        self.distance
    }

    pub const fn target_row(&self, row: usize) -> usize {
        match self.direction {
            ScrollDirection::Up => row.saturating_sub(self.distance),
            ScrollDirection::Down => row.saturating_add(self.distance),
        }
    }

    pub fn viewport_start(&self, scroll: usize, row: usize, scrolloff: usize) -> usize {
        scroll_with_margin(self.target_row(scroll), row, self.height, scrolloff)
    }
}

/// Cursor row when revealing a jump target spanning `rows` display rows.
/// A target taller than the viewport starts near the top, keeping the cursor visible.
pub fn jump_cursor_offset(height: usize, rows: usize, before_cursor: usize) -> usize {
    let context = if rows <= height {
        (height - rows) / 2
    } else {
        scroll_margin(height, 2)
    };
    (context + before_cursor).min(height.saturating_sub(1))
}

/// Scroll by display rows without adding blank space below the last row.
/// A jump may already have left the viewport past the last full page.
pub fn scroll_by_rows(scroll: usize, delta: isize, rows: usize, height: usize) -> usize {
    let last_full_page = rows.saturating_sub(height.max(1));
    scroll
        .saturating_add_signed(delta)
        .min(scroll.max(last_full_page))
}

/// Keeps the cursor within the viewport margins after a requested scroll.
pub fn scroll_with_margin(scroll: usize, row: usize, height: usize, scrolloff: usize) -> usize {
    let height = height.max(1);
    let margin = scroll_margin(height, scrolloff);
    let first = row.saturating_sub(height - 1 - margin);
    let last = row.saturating_sub(margin);
    scroll.clamp(first, last)
}

/// The furthest viewport start that keeps the final row within the cursor margins.
pub fn scroll_limit_with_margin(rows: usize, height: usize, scrolloff: usize) -> usize {
    rows.saturating_sub(scroll_margin(height, scrolloff) + 1)
}

pub fn scroll_margin(height: usize, scrolloff: usize) -> usize {
    scrolloff.min(height.saturating_sub(1) / 2)
}
