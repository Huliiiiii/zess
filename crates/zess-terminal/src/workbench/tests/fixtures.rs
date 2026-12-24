use zess_plugin::{
    CommandImplementation, ItemSelection, PluginOutput, PluginRegistrar, PreviewContent,
    PreviewLayout, PreviewPane, Registry,
};
use zess_protocol::{
    BufferSummary, ClientMessage, ClientWorkspace, TextMetrics, TextRange, ViewContent,
    document::DocumentSnapshot,
    resource::{PageInput, PageMetadata, ResourceEvent, ResourceRequest},
    workspace_view::{LayerContent, pages::PagePosition},
};
use zess_ui::{Display, DisplayRow, Frame, FrameRow, MouseKind, fitting_prefix};

use super::*;

pub(super) struct Terminal {
    pub(super) workbench: Workbench,
    pub(super) state: SessionSnapshot,
    pub(super) width: u16,
    pub(super) height: u16,
}

impl Terminal {
    pub(super) fn document(text: &str) -> Self {
        let state = SessionSnapshot {
            workspace: ClientWorkspace {
                current: Some(7),
                buffers: vec![7],
            },
            focused_view: Some(1),
            views: vec![ViewSnapshot {
                view_id: 1,
                buffer_id: 7,
                kind: "text".into(),
                command_buffer_kind: None,
                title: "note.txt".into(),
                header: String::new(),
                tabs: vec![],
                loading: false,
                column_alignment: zess_ui::ColumnAlignment::default(),
                right_inset: 0,
                version: Some(1),
                mode: "normal".into(),
                content: ViewContent::Text { lines: vec![] },
                selection: ViewSelection::Text {
                    ranges: vec![TextRange { anchor: 0, head: 1 }],
                    primary: 0,
                },
                scroll: 0,
                horizontal_scroll: 0,
                text_metrics: Some(TextMetrics {
                    line_count: text.lines().count() + 1,
                    tab_width: 4,
                }),
                statusline: None,
                options: None,
                key_scopes: vec!["global".into(), "text".into()],
            }],
            buffers: vec![BufferSummary {
                id: 7,
                kind: BufferKind::Text { path: None },
                modified: false,
                deleted: false,
                definition_supported: false,
                diagnostics: None,
            }],
            ..Default::default()
        };
        let mut workbench = Workbench::default();
        workbench.synchronize(&state);
        workbench
            .apply_document(
                DocumentEvent::Snapshot(DocumentSnapshot {
                    buffer_id: 7,
                    version: 1,
                    text: text.into(),
                    path: None,
                    language: None,
                    modified: false,
                    readonly: false,
                    history: zess_protocol::document::DocumentHistory::default(),
                }),
                &state,
            )
            .unwrap();
        Self {
            workbench,
            state,
            width: 80,
            height: 24,
        }
    }

    pub(super) fn render(&mut self) -> Frame {
        self.workbench
            .render(&self.state, self.width, self.height)
            .unwrap()
    }

    pub(super) fn mouse(&mut self, kind: MouseKind, (column, row): (u16, u16)) -> Vec<Effect> {
        self.workbench
            .mouse(
                &MouseEvent { kind, column, row },
                &self.state,
                self.width,
                self.height,
            )
            .unwrap()
    }

    pub(super) fn key(&mut self, key: &str) -> Vec<Effect> {
        self.workbench.key(key, &self.state, self.width).unwrap()
    }

    pub(super) fn native(&mut self, name: &str) {
        self.workbench
            .native(name, json!({}), &self.state, &mut Vec::new())
            .unwrap();
    }

    pub(super) fn bindings(&mut self, bindings: &[(&str, &str, &[&str], &str)]) {
        let mut registry = Registry::<()>::default();
        registry.mode("files", "filter");
        for &(scope, mode, keys, command) in bindings {
            registry.register_action(
                command,
                command,
                zess_plugin::CommandScope::Workspace,
                CommandImplementation::Native,
            );
            registry.keymap.map(
                scope,
                mode,
                keys.iter().map(|key| (*key).into()).collect(),
                Some(command.into()),
            );
        }
        self.workbench.set_catalog(registry.binding_catalog());
    }

    pub(super) fn active_view(&self) -> u64 {
        self.workbench.active_pane().unwrap().view_id
    }

    pub(super) fn selection(&self) -> (usize, usize) {
        let cursor = &self
            .workbench
            .documents
            .text(7)
            .unwrap()
            .selections(self.active_view())[0];
        (cursor.anchor_column, cursor.column)
    }
}

pub(super) fn row_text(row: &FrameRow) -> String {
    row.spans.iter().map(|span| span.text.as_str()).collect()
}

pub(super) fn cell(frame: &Frame, text: &str) -> (u16, u16) {
    for (row, line) in frame.rows.iter().enumerate() {
        let line = row_text(line);
        if let Some(offset) = line.find(text) {
            let (_, width) = fitting_prefix(std::iter::once(&line[..offset]), usize::MAX);
            return (
                u16::try_from(width).expect("the fixture column fits the terminal width"),
                u16::try_from(row).expect("the fixture row fits the terminal height"),
            );
        }
    }
    panic!("no rendered cell for {text:?}");
}

pub(super) fn item(id: &str) -> DisplayRow {
    DisplayRow {
        id: id.into(),
        text: id.into(),
        ..Default::default()
    }
}

pub(super) fn single_selection(id: &str) -> ItemSelection {
    ItemSelection {
        primary: Some(id.into()),
        selected: vec![id.into()],
        anchor: Some(id.into()),
    }
}

pub(super) fn preview(content: PreviewContent) -> HostRequest {
    HostRequest::PreviewGroup {
        panes: vec![PreviewPane::Surface {
            id: "main".into(),
            path: "preview.txt".into(),
            header: String::new(),
            loading: false,
            content,
        }],
        layout: PreviewLayout::Rows,
        focus: false,
    }
}

pub(super) fn text_preview(text: String) -> HostRequest {
    preview(PreviewContent::Text { text })
}

impl Terminal {
    pub(super) fn open_files(&mut self, rows: Vec<DisplayRow>, requests: Vec<HostRequest>) -> u64 {
        self.open_files_with_options(
            rows,
            requests,
            json!({"double-click-command": "files.toggle"}),
        )
    }

    pub(super) fn open_files_with_options(
        &mut self,
        rows: Vec<DisplayRow>,
        requests: Vec<HostRequest>,
        options: Value,
    ) -> u64 {
        self.workbench
            .apply_request(
                HostRequest::OpenBuffer {
                    focus: false,
                    kind: "files".into(),
                    argument: json!({}),
                },
                &self.state,
            )
            .unwrap();
        let subscription = self.workbench.pages.subscription().unwrap();
        let selection = single_selection(&rows[0].id);
        self.publish_with_options(
            subscription,
            0,
            PluginOutput {
                display: Some(Display {
                    rows,
                    ..Default::default()
                }),
                selection: Some(selection),
                requests,
                ..Default::default()
            },
            options,
        );
        subscription
    }

    pub(super) fn publish(&mut self, subscription_id: u64, generation: u64, output: PluginOutput) {
        self.publish_with_options(
            subscription_id,
            generation,
            output,
            json!({"double-click-command": "files.toggle"}),
        );
    }

    pub(super) fn publish_with_options(
        &mut self,
        subscription_id: u64,
        generation: u64,
        output: PluginOutput,
        options: Value,
    ) {
        self.workbench
            .apply_resource(
                ResourceUpdate {
                    cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                    kind: zess_protocol::resource::ResourceUpdateKind::default(),
                    subscription_id,
                    generation,
                    document_scoped: false,
                    document: None,
                    patch_revision: None,
                    metadata: Some(PageMetadata {
                        item_filter_domain: zess_plugin::ItemFilterDomain::default(),
                        cache_policy: zess_plugin::PageCachePolicy::FileTree,
                        view_id: 2,
                        buffer_id: 8,
                        options,
                    }),
                    output,
                },
                &self.state,
            )
            .unwrap();
    }

    pub(super) fn page(&self, view_id: u64) -> PagePosition {
        let mut saved = self.workbench.workspace_view(&self.state);
        let layer = saved.stacks.remove(&view_id).unwrap().pop().unwrap();
        let LayerContent::Page(page) = layer.content else {
            panic!("expected a visible page");
        };
        *page
    }

    pub(super) fn active_page(&self) -> PagePosition {
        self.page(self.active_view())
    }

    pub(super) fn updates(&self, subscription: u64) -> Vec<(ResourceEvent, PageInput)> {
        self.workbench
            .pages
            .take_requests()
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::Resource {
                    request:
                        ResourceRequest::Update {
                            subscription_id,
                            input,
                            event,
                        },
                } if subscription_id == subscription => Some((event, input)),
                _ => None,
            })
            .collect()
    }

    pub(super) fn last_update(&self, subscription: u64) -> (ResourceEvent, PageInput) {
        self.updates(subscription).pop().unwrap()
    }
}
