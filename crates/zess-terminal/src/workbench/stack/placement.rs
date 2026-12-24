use super::*;

impl Workbench {
    pub(in crate::workbench) fn reveal_stack_layer(&mut self, id: u64) -> Result<u64> {
        let view = self
            .stack_layer_view(id)
            .context("the target layer was closed")?;
        if self.stack_top(view) != Some(id) {
            self.capture_stacks();
            let layers = self.stack.remove(&[id]);
            self.stack.layers.get_mut(&view).unwrap().extend(layers);
            self.project_stacks()?;
        }
        Ok(view)
    }

    fn adjacent_pane(&self, view: u64, side: Direction) -> Option<u64> {
        let area = self.editor_area(self.width, self.editor.source_height(self.height));
        self.panes.as_ref()?.neighbor(view, side, area)
    }

    fn empty_scratch_pane(&self, view: u64, state: &SessionSnapshot) -> bool {
        let PaneSurface::Document { buffer_id, .. } = self.pane_surface(view) else {
            return false;
        };
        state.buffers.iter().any(|buffer| {
            buffer.id == buffer_id
                && matches!(buffer.kind, BufferKind::Text { path: None })
                && !buffer.modified
        }) && self.documents.modified(buffer_id) == Some(false)
            && self.documents.text(buffer_id).is_some_and(|text| {
                text.path().is_none() && !text.readonly() && text.rope().len_chars() == 0
            })
    }

    pub(in crate::workbench) fn open_adjacent_stack(
        &mut self,
        view: u64,
        side: Direction,
        ratio: SplitRatio,
        state: &SessionSnapshot,
    ) -> u64 {
        if let Some(neighbor) = self.adjacent_pane(view, side)
            && self.empty_scratch_pane(neighbor, state)
        {
            self.focus_pane(neighbor);
            neighbor
        } else {
            self.split_stack(view, side, ratio)
        }
    }

    pub(in crate::workbench) fn place_layer_pair(
        &mut self,
        view: u64,
        target: Option<u64>,
        side: Direction,
        ratio: SplitRatio,
        state: &SessionSnapshot,
    ) -> Result<(u64, u64)> {
        self.capture_stacks();
        let neighbor = self.adjacent_pane(view, side.opposite());
        let target_view = if let Some(id) = target {
            self.reveal_stack_layer(id)?
        } else {
            neighbor
                .filter(|&view| self.empty_scratch_pane(view, state))
                .unwrap_or(view)
        };
        let host = if neighbor == Some(target_view) {
            view
        } else {
            self.open_adjacent_stack(target_view, side, ratio, state)
        };
        Ok((host, target_view))
    }

    pub(in crate::workbench) fn move_layer_beside(
        &mut self,
        view: u64,
        id: u64,
        side: Direction,
        ratio: SplitRatio,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.capture_stacks();
        let focus = self.active_pane().unwrap().view_id;
        let target = self.open_adjacent_stack(view, side, ratio, state);
        let index = self.stack.layers[&target].len();
        self.move_layers(view, &[id], target, index, focus)
    }
}
