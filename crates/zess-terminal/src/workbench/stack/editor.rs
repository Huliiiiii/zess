use super::*;
use crate::workbench::surface::FileLayer;

pub(in crate::workbench) enum EditorLayer {
    Document(DocumentEditor),
    Draft(Box<Draft>),
}

impl StackState {
    pub(in crate::workbench) fn has_editor(&self) -> bool {
        !self.editors.is_empty()
    }

    pub(in crate::workbench) fn is_editor(&self, id: u64) -> bool {
        self.editors.contains_key(&id)
    }

    pub(in crate::workbench) fn draft(&self) -> Option<(u64, &Draft)> {
        self.editors.iter().find_map(|(&id, editor)| match editor {
            EditorLayer::Draft(draft) => Some((id, draft.as_ref())),
            EditorLayer::Document(_) => None,
        })
    }

    pub(in crate::workbench) fn document_editor(&self) -> Option<(u64, &DocumentEditor)> {
        self.editors.iter().find_map(|(&id, editor)| match editor {
            EditorLayer::Document(editor) => Some((id, editor)),
            EditorLayer::Draft(_) => None,
        })
    }

    pub(super) fn push_editor(&mut self, view: u64, editor: EditorLayer) -> Option<u64> {
        let source = self
            .layers
            .get(&view)
            .and_then(|layers| layers.last())
            .map(|layer| layer.id);
        let content = match &editor {
            EditorLayer::Document(_) => LayerContent::PageDocument { source },
            EditorLayer::Draft(_) => LayerContent::Draft { source },
        };
        let id = self.push(view, content);
        self.editors.insert(id, editor);
        source
    }

    fn remove_editor(&mut self, id: u64) -> Option<(u64, EditorLayer)> {
        let editor = self.editors.remove(&id)?;
        for (&view, layers) in &mut self.layers {
            if let Some(index) = layers.iter().position(|layer| layer.id == id) {
                layers.remove(index);
                return (index == layers.len()).then_some((view, editor));
            }
        }
        unreachable!("a live editor belongs to a stack")
    }
}

impl Workbench {
    pub(in crate::workbench) fn active_editor_id(&self) -> Option<u64> {
        let view = self
            .panes
            .as_ref()
            .map_or(0, |panes| panes.active().view_id);
        let id = self.stack_top(view)?;
        self.stack.is_editor(id).then_some(id)
    }

    pub(in crate::workbench) fn active_draft(&self) -> Option<&Draft> {
        match self.stack.editors.get(&self.active_editor_id()?)? {
            EditorLayer::Draft(draft) => Some(draft.as_ref()),
            EditorLayer::Document(_) => None,
        }
    }

    pub(in crate::workbench) fn active_draft_mut(&mut self) -> Option<&mut Draft> {
        let id = self.active_editor_id()?;
        match self.stack.editors.get_mut(&id)? {
            EditorLayer::Draft(draft) => Some(draft.as_mut()),
            EditorLayer::Document(_) => None,
        }
    }

    pub(in crate::workbench) fn stored_draft(&self) -> Option<&Draft> {
        self.stack.draft().map(|(_, draft)| draft)
    }

    pub(in crate::workbench) fn stored_document_editor(&self) -> Option<&DocumentEditor> {
        self.stack.document_editor().map(|(_, editor)| editor)
    }

    pub(in crate::workbench) fn active_document_editor_mut(
        &mut self,
    ) -> Option<&mut DocumentEditor> {
        let id = self.active_editor_id()?;
        match self.stack.editors.get_mut(&id)? {
            EditorLayer::Document(editor) => Some(editor),
            EditorLayer::Draft(_) => None,
        }
    }

    pub(in crate::workbench) fn fullscreen_pane(&self) -> Option<DocumentPane> {
        let pane = self.panes.as_ref()?.active();
        let layer = self
            .stack
            .layers
            .get(&pane.view_id)
            .and_then(|layers| stack::visible_layer(layers))?;
        match self.stack.editors.get(&layer.id)? {
            EditorLayer::Document(editor) => Some(editor.pane()),
            EditorLayer::Draft(_) => None,
        }
    }

    pub(in crate::workbench) fn stored_file_mut(&mut self) -> Option<&mut FileLayer> {
        self.stack
            .editors
            .values_mut()
            .find_map(|entry| match entry {
                EditorLayer::Document(DocumentEditor::File(file)) => Some(file),
                _ => None,
            })
    }

    pub(in crate::workbench) fn push_editor(&mut self, editor: EditorLayer) {
        self.capture_stacks();
        let view = self.active_pane().map_or(0, |pane| pane.view_id);
        self.editor.reset_input();
        if matches!(editor, EditorLayer::Document(_)) {
            self.pages.suspend();
        }
        if let Some(source) = self.stack.push_editor(view, editor) {
            self.record_layer_jump(view, source);
        }
    }

    pub(in crate::workbench) fn show_fullscreen(&mut self, editor: DocumentEditor) {
        let pane = editor.pane();
        self.focus_pane(pane.view_id);
        self.push_editor(EditorLayer::Document(editor));
        self.documents.open(pane.buffer_id);
    }

    pub(in crate::workbench) fn remove_editor(&mut self, id: u64) {
        let Some((view, removed)) = self.stack.remove_editor(id) else {
            return;
        };
        self.editor.reset_input();
        if matches!(removed, EditorLayer::Document(_))
            && self.stack.layers[&view]
                .last()
                .is_none_or(|layer| matches!(layer.content, LayerContent::Page(_)))
            && let Some(pages) = self.pages_mut(view)
        {
            pages.resume();
        }
    }

    pub(crate) fn page_document_closed(&mut self, buffer: u64) {
        if let Some((id, editor)) = self.stack.document_editor()
            && editor.pane().buffer_id == buffer
        {
            self.remove_editor(id);
        }
    }
}
