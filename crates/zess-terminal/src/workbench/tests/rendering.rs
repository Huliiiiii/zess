use super::*;
use zess_error::ErrorReport;
use zess_plugin::{
    BindingCatalog, ItemSelection, PluginOutput, PluginRegistrar, PreviewContent, StatusConfig,
    StatusElement, StatusLayout, StatusLine,
};
use zess_protocol::{
    BufferSummary, ClientMessage, ClientWorkspace,
    document::DocumentSnapshot,
    resource::{PageMetadata, ResourceEvent, ResourceRequest},
};
use zess_ui::{Display, DisplayRow, Span, spans_width};

fn document() -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot {
        workspace: ClientWorkspace {
            current: Some(7),
            buffers: vec![7],
        },
        buffers: vec![BufferSummary {
            id: 7,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            lsp: zess_protocol::LanguageServerCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.synchronize(&state);
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                text: "line of text".into(),
                version: 1,
                modified: false,
                readonly: false,
                path: None,
                language: None,
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    (workbench, state)
}

#[test]
fn diagnostic_jump_ignores_ranges_while_local_edits_are_pending() {
    let (mut workbench, mut state) = document();
    let DocumentPane { buffer_id, view_id } = workbench.active_pane().unwrap();
    state.buffers[0].diagnostics = Some(zess_protocol::DocumentDiagnostics {
        version: 1,
        ranges: vec![8..9, 10..11],
    });
    let jump = |workbench: &mut Workbench| {
        workbench
            .native(
                "goto-first-diagnostic",
                Value::Null,
                &state,
                &mut Vec::new(),
            )
            .unwrap();
    };
    jump(&mut workbench);
    assert_eq!(
        workbench.documents.position(buffer_id, view_id),
        Some((0, 8))
    );

    workbench
        .documents
        .edit(buffer_id, view_id, |text| {
            text.select_at(view_id, 0, false);
            text.execute(view_id, TextCommand::Delete)
        })
        .unwrap();
    assert_eq!(workbench.documents.synchronized_version(buffer_id), None);
    jump(&mut workbench);
    assert_eq!(
        workbench.documents.position(buffer_id, view_id),
        Some((0, 0))
    );
}

fn status_config() -> StatusConfig {
    StatusConfig {
        builtin_statuslines: ["default".into(), "preview".into(), "diff".into()].into(),
        mode_labels: [
            ("normal".into(), "NOR".into()),
            ("select".into(), "SEL".into()),
        ]
        .into(),
        ..Default::default()
    }
}

fn set_status_config(workbench: &mut Workbench, status: StatusConfig) {
    let mut catalog = BindingCatalog::default();
    catalog.status = status;
    workbench.set_catalog(catalog);
}

fn publish_page(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    display: Display,
    preview: Option<PreviewContent>,
) {
    let subscription_id = workbench.pages.subscription().unwrap();
    workbench
        .apply_resource(
            ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: zess_protocol::resource::ResourceUpdateKind::default(),
                subscription_id,
                generation: 0,
                document_scoped: false,
                metadata: Some(PageMetadata {
                    item_filter_domain: zess_plugin::ItemFilterDomain::default(),
                    cache_policy: zess_plugin::PageCachePolicy::Rows,
                    view_id: 1000 + subscription_id,
                    buffer_id: 2000 + subscription_id,
                    options: Value::Null,
                }),
                document: None,
                output: PluginOutput {
                    display: Some(Display {
                        rows: vec![DisplayRow {
                            id: "file".into(),
                            text: "file".into(),
                            ..Default::default()
                        }],
                        ..display
                    }),
                    selection: Some(ItemSelection {
                        primary: Some("file".into()),
                        selected: vec!["file".into()],
                        anchor: Some("file".into()),
                    }),
                    requests: preview
                        .map(|content| HostRequest::Preview {
                            path: "selected-file.txt".into(),
                            content,
                            focus: true,
                        })
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            },
            state,
        )
        .unwrap();
}

#[test]
fn document_status_uses_the_local_cursor_position_after_resize() {
    let (mut workbench, state) = document();
    set_status_config(&mut workbench, status_config());
    for width in [1, 2, 3, 80] {
        let frame = workbench.render(&state, width, 10).unwrap();
        let status = &frame.rows.last().unwrap().spans;
        assert_eq!(spans_width(status), usize::from(width));
        if width == 80 {
            assert!(status.iter().any(|span| span.text == "1 sel  1:1  UTF-8"));
        }
    }

    workbench
        .native("move-right", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let frame = workbench.render(&state, 80, 10).unwrap();
    assert!(
        frame
            .rows
            .last()
            .unwrap()
            .spans
            .iter()
            .any(|span| span.text == "1 sel  1:2  UTF-8")
    );
}

#[test]
fn document_status_displays_remote_paths_without_windows_verbatim_prefixes() {
    let (mut workbench, mut state) = document();
    set_status_config(&mut workbench, status_config());

    for (workspace, path, expected) in [
        (
            r"\\?\C:\project",
            r"\\?\C:\Users\Fox\.ssh\config",
            r"C:\Users\Fox\.ssh\config",
        ),
        (
            r"\\?\C:\project",
            r"\\?\C:\project\src\main.rs",
            r"src\main.rs",
        ),
        (
            r"\\?\C:\project",
            r"\\?\UNC\server\share\config",
            r"\\server\share\config",
        ),
        (
            r"\\?\C:\project",
            r"\\?\Volume{abc}\config",
            r"\\?\Volume{abc}\config",
        ),
        ("/project", r"/project/\\?\C:\config", r"\\?\C:\config"),
    ] {
        state.workspace_root = workspace.into();
        state.buffers[0].kind = BufferKind::Text {
            path: Some(path.into()),
        };

        let frame = workbench.render(&state, 80, 10).unwrap();
        let status = &frame.rows.last().unwrap().spans;
        assert!(
            status.iter().any(|span| span.text == expected),
            "{status:?}"
        );
    }
}

#[test]
fn a_configured_document_statusline_fits_the_pane_and_can_be_hidden() {
    let (mut workbench, mut state) = document();
    let mut config = status_config();
    config.builtin_components = ["position".into(), "encoding".into()].into();
    config.layouts.insert(
        "text".into(),
        StatusLayout {
            center: Some(vec![StatusElement::Literal("中心".into())]),
            right: Some(vec![StatusElement::Join {
                separator: " · ".into(),
                elements: vec![
                    StatusElement::Component("position".into()),
                    StatusElement::Component("encoding".into()),
                ],
            }]),
            ..Default::default()
        },
    );
    set_status_config(&mut workbench, config);
    for width in [1, 2, 3, 12, 80] {
        let frame = workbench.render(&state, width, 10).unwrap();
        let status = &frame.rows.last().unwrap().spans;
        assert_eq!(spans_width(status), usize::from(width));
        if width == 80 {
            let text = status
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>();
            assert_eq!(text.find("中心"), Some(38));
            assert!(text.ends_with("1:1 · UTF-8"), "{text:?}");
        }
    }

    state.text_options = json!({"statusline": ""});
    let frame = workbench.render(&state, 80, 10).unwrap();
    assert!(frame.rows.last().unwrap().spans.iter().all(|span| {
        span.text.trim().is_empty() && span.style.is_empty() && span.base_style.is_none()
    }));
    assert!(workbench.statuslines.requests().is_empty());
}

#[test]
fn a_failed_status_formatter_keeps_the_last_line_with_the_current_pane_background() {
    let (mut workbench, mut state) = document();
    state.text_options = json!({"statusline": "custom"});
    workbench.set_catalog(BindingCatalog::default());
    workbench.render(&state, 80, 10).unwrap();
    let requests = workbench.statuslines.requests();
    let [ClientMessage::FormatStatusline { id, name, context }] = requests.as_slice() else {
        panic!("expected the document's status request");
    };
    assert_eq!(name, "custom");
    assert!(context.active);
    workbench
        .statuslines
        .receive(
            *id,
            Ok(StatusLine {
                left: vec![
                    Span {
                        text: "explicit".into(),
                        style: "status".into(),
                        base_style: None,
                    },
                    Span {
                        text: " cached".into(),
                        style: String::new(),
                        base_style: None,
                    },
                ],
                center: Vec::new(),
                right: Vec::new(),
            }),
        )
        .unwrap();
    let frame = workbench.render(&state, 80, 10).unwrap();
    let status = &frame.rows.last().unwrap().spans;
    assert_eq!(spans_width(status), 80);
    assert!(
        status
            .iter()
            .all(|span| span.base_style.as_deref() == Some("status"))
    );

    workbench
        .native("vsplit", Value::Null, &state, &mut Vec::new())
        .unwrap();
    workbench.render(&state, 24, 10).unwrap();
    let requests = workbench.statuslines.requests();
    let id = requests
        .iter()
        .find_map(|request| match request {
            ClientMessage::FormatStatusline { id, context, .. } if !context.active => Some(*id),
            _ => None,
        })
        .unwrap();
    let error = ErrorReport::message("formatter failed");
    assert_eq!(
        workbench.statuslines.receive(id, Err(error.clone())),
        Err(error)
    );
    let frame = workbench.render(&state, 24, 10).unwrap();
    let status = &frame.rows.last().unwrap().spans;
    let divider = status
        .iter()
        .position(|span| span.style == "window")
        .unwrap();
    let status = &status[..divider];
    assert_eq!(spans_width(status), 11);
    assert!(
        status
            .iter()
            .all(|span| span.base_style.as_deref() == Some("status.inactive"))
    );
    assert_eq!(
        (status[0].text.as_str(), status[0].style.as_str()),
        ("explicit", "status")
    );
    assert_eq!(status[1].text, " ca");
    assert!(status[1].style.is_empty());
}

#[test]
fn git_status_counts_and_padding_follow_the_pane_background() {
    let (mut workbench, state) = document();
    set_status_config(&mut workbench, status_config());
    workbench.pages.open("git-commit-files", json!({}));
    let display = Display {
        status: json!({"git": {"additions": 123456, "deletions": 4}}),
        right_inset: 1,
        ..Display::default()
    };
    publish_page(&mut workbench, &state, display, None);

    let frame = workbench.render(&state, 80, 10).unwrap();
    let active = &frame.rows.last().unwrap().spans;
    assert_eq!(spans_width(active), 80);
    let title = active
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert!(title.starts_with(" NOR  git-commit-files"), "{title:?}");
    assert!(
        active
            .iter()
            .all(|span| span.base_style.as_deref() == Some("status"))
    );

    workbench
        .native("vsplit", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let frame = workbench.render(&state, 80, 10).unwrap();
    let status = &frame.rows.last().unwrap().spans;
    let divider = status
        .iter()
        .position(|span| span.style == "window")
        .unwrap();
    let inactive = &status[..divider];
    assert_eq!(spans_width(inactive), 39);
    assert!(
        inactive
            .iter()
            .all(|span| span.base_style.as_deref() == Some("status.inactive"))
    );

    for spans in [active.as_slice(), inactive] {
        let text = spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert!(text.ends_with("+123456  -4 "), "{text:?}");
        assert!(
            spans
                .iter()
                .any(|span| span.text == "+123456" && span.style == "git.added")
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "-4" && span.style == "git.deleted")
        );
    }
}

#[test]
fn a_counted_resize_moves_the_divider_once_and_swapping_keeps_it_in_place() {
    let mut terminal = fixtures::Terminal::document("abc");
    terminal.width = 81;
    terminal.bindings(&[
        ("global", "normal", &["C-w", ">"], "resize-wider"),
        ("global", "normal", &["C-w", "H"], "swap-left"),
    ]);
    terminal.native("vsplit");
    terminal.render();
    let active = terminal.active_view();
    let widths = |terminal: &fixtures::Terminal| {
        terminal
            .workbench
            .pane_rectangles(81, 24)
            .into_iter()
            .map(|(pane, area)| (pane.view_id, area.width))
            .collect::<Vec<_>>()
    };

    for key in ["3", "C-w", ">"] {
        terminal.key(key);
    }
    assert_eq!(widths(&terminal), [(1, 37), (active, 43)]);

    for key in ["C-w", ">"] {
        terminal.key(key);
    }
    assert_eq!(widths(&terminal), [(1, 36), (active, 44)]);

    for key in ["C-w", "H"] {
        terminal.key(key);
    }
    assert_eq!(widths(&terminal), [(active, 36), (1, 44)]);
    assert_eq!(terminal.active_view(), active);
}

#[test]
fn split_panes_show_their_own_mode_labels() {
    for (kind, select, escape) in [
        ("text", "select-mode", "escape"),
        ("files", "data.select-mode", "data.escape"),
        ("git-commit-files", "data.select-mode", "data.escape"),
    ] {
        let (mut workbench, state) = document();
        set_status_config(&mut workbench, status_config());
        if kind != "text" {
            workbench.pages.open(kind, json!({}));
            publish_page(&mut workbench, &state, Display::default(), None);
        }
        let source = workbench.active_pane().unwrap().view_id;
        workbench
            .native("vsplit", Value::Null, &state, &mut Vec::new())
            .unwrap();
        let sibling = workbench.active_pane().unwrap().view_id;
        workbench.focus_pane(source);

        for (width, normal, selected) in [
            (10, "NOR", "SEL"),
            (11, " NOR ", " SEL "),
            (80, " NOR ", " SEL "),
        ] {
            let frame = workbench.render(&state, width, 24).unwrap();
            let label = &frame.rows.last().unwrap().spans[0];
            assert_eq!(
                (label.text.as_str(), label.style.as_str()),
                (normal, "status.normal"),
                "{kind}: width {width}"
            );

            workbench
                .native(select, Value::Null, &state, &mut Vec::new())
                .unwrap();
            let frame = workbench.render(&state, width, 24).unwrap();
            let label = &frame.rows.last().unwrap().spans[0];
            assert_eq!(
                (label.text.as_str(), label.style.as_str()),
                (selected, "status.select"),
                "{kind}: width {width}"
            );
            workbench.focus_pane(sibling);
            let frame = workbench.render(&state, width, 24).unwrap();
            let label = &frame.rows.last().unwrap().spans[0];
            assert_eq!(
                (label.text.as_str(), label.style.as_str()),
                (selected, "status.inactive"),
                "{kind}: width {width}"
            );
            workbench.focus_pane(source);
            workbench
                .native(escape, Value::Null, &state, &mut Vec::new())
                .unwrap();
        }

        for _ in 0..4 {
            workbench
                .native("vsplit", Value::Null, &state, &mut Vec::new())
                .unwrap();
        }
        if kind != "text" {
            publish_page(&mut workbench, &state, Display::default(), None);
        }
        for width in [80, 60] {
            let frame = workbench.render(&state, width, 24).unwrap();
            let label = frame
                .rows
                .last()
                .unwrap()
                .spans
                .iter()
                .find(|span| span.style == "status.normal")
                .unwrap();
            assert_eq!(label.text.trim(), "NOR", "{kind}: width {width}");
        }
    }
}

#[test]
fn interactive_previews_use_their_mode_without_the_filename_in_the_statusline() {
    for (content, formatter, style, label) in [
        (
            PreviewContent::Text {
                text: "preview content".into(),
            },
            "preview",
            "status.normal",
            " NOR ",
        ),
        (
            PreviewContent::Diff {
                text: "@@ -1 +1 @@\n-before\n+after\n".into(),
            },
            "diff",
            "status.hunk",
            " HUN ",
        ),
    ] {
        let (mut workbench, state) = document();
        let mut config = status_config();
        config
            .view_options
            .insert(formatter.into(), json!({"statusline": formatter}));
        set_status_config(&mut workbench, config);
        workbench.pages.open("files", json!({}));
        publish_page(&mut workbench, &state, Display::default(), Some(content));
        let frame = workbench.render(&state, 100, 24).unwrap();

        let status = frame
            .rows
            .iter()
            .find(|row| row.spans.iter().any(|span| span.style == style))
            .unwrap();
        let mode = status
            .spans
            .iter()
            .find(|span| span.style == style)
            .unwrap();
        assert_eq!(mode.text, label);
        assert!(status.spans.iter().all(|span| {
            !span.text.contains("selected-file.txt") && !span.text.contains("readonly")
        }));
    }
}

#[test]
fn the_document_register_prompt_stays_visible_until_cancelled() {
    let (mut workbench, state) = document();
    workbench
        .native("select-register", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let frame = workbench.render(&state, 80, 10).unwrap();
    assert_eq!(frame.prompt, "Register: type a name · [Esc] to cancel");

    workbench.key("a", &state, 80).unwrap();
    let frame = workbench.render(&state, 80, 10).unwrap();
    assert_eq!(frame.prompt, "Register \"a");

    workbench.key("Esc", &state, 80).unwrap();
    assert!(workbench.render(&state, 80, 10).unwrap().prompt.is_empty());
}

#[test]
fn text_object_hints_follow_pending_input_in_documents_and_preview_text() {
    for preview in [false, true] {
        let (mut workbench, state) = document();
        let mut registry = zess_plugin::Registry::<()>::default();
        for (key, command) in [("i", "textobject-inside"), ("a", "textobject-around")] {
            registry.register_action(
                command,
                "",
                zess_plugin::CommandScope::Workspace,
                zess_plugin::CommandImplementation::Native,
            );
            registry.binding("text", "normal", &["m", key], command);
        }
        workbench.set_catalog(registry.binding_catalog());
        if preview {
            workbench.pages.open("files", json!({}));
            publish_page(
                &mut workbench,
                &state,
                Display::default(),
                Some(PreviewContent::Text {
                    text: "word in a preview".into(),
                }),
            );
        }

        for (key, title, last_key) in [("i", "Match inside", "w"), ("a", "Match around", "Esc")] {
            for key in ["m", key] {
                workbench.key(key, &state, 80).unwrap();
            }
            let frame = workbench.render(&state, 80, 12).unwrap();
            assert!(frame.prompt.is_empty());
            let mut hints = frame.rows.iter().flat_map(|row| &row.spans);
            assert!(hints.any(|span| span.text.trim() == title));
            assert!(
                hints.any(|span| span.style == "popup" && span.text.trim_end().ends_with("Word"))
            );

            workbench.key(last_key, &state, 80).unwrap();
            let frame = workbench.render(&state, 80, 12).unwrap();
            assert!(frame.prompt.is_empty());
            assert!(
                !frame
                    .rows
                    .iter()
                    .flat_map(|row| &row.spans)
                    .any(|span| span.style == "popup" || span.text.trim() == title)
            );
            let selection = if preview {
                let (text, view) = workbench.pages.preview_text().unwrap();
                text.selections(view)
            } else {
                workbench.documents.text(7).unwrap().selections(1)
            };
            assert_eq!(selection[0].anchor_column, 0);
            assert_eq!(selection[0].column, 3);
        }
    }
}

#[test]
fn a_file_page_prompts_for_the_register_until_a_name_or_cancellation() {
    let (mut workbench, state) = document();
    workbench.pages.open("files", json!({}));
    publish_page(&mut workbench, &state, Display::default(), None);
    for (key, expected) in [("a", Some('a')), ("Esc", None)] {
        workbench
            .native("data.select-register", Value::Null, &state, &mut Vec::new())
            .unwrap();
        assert_eq!(
            workbench.render(&state, 80, 10).unwrap().prompt,
            "Select register"
        );
        workbench.key(key, &state, 80).unwrap();
        assert!(workbench.render(&state, 80, 10).unwrap().prompt.is_empty());
        let requests = workbench.pages.take_requests();
        let register = requests.iter().find_map(|request| match request {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        event: ResourceEvent::Register,
                        input,
                        ..
                    },
            } => Some(input.register),
            _ => None,
        });
        assert_eq!(register, Some(expected));
    }
}

#[test]
fn a_git_yank_submitted_through_the_command_prompt_uses_the_selected_register_once() {
    let (mut workbench, state) = document();
    workbench.pages.open("git-commit-files", json!({}));
    publish_page(&mut workbench, &state, Display::default(), None);

    let mut registry = zess_plugin::Registry::<()>::default();
    registry.buffer_command(
        "git.commit-files.yank-absolute-path",
        "",
        "git-commit-files",
        "yank-absolute-path",
    );
    for (scope, mode, key, command) in [
        ("git-commit-files", "normal", "\"", "data.select-register"),
        ("global", "normal", ":", "command-prompt"),
        ("global", "prompt", "Enter", "prompt.submit"),
        ("global", "prompt", "Esc", "prompt.cancel"),
    ] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            zess_plugin::CommandImplementation::Native,
        );
        registry.binding(scope, mode, &[key], command);
    }
    workbench.set_catalog(registry.binding_catalog());

    for (keys, expected) in [
        (&["\"", "*"][..], Some('*')),
        (&[][..], None),
        (&["\"", "*", ":", "Esc"][..], None),
        (&["\"", "*", ":", "Enter"][..], None),
    ] {
        for key in keys {
            workbench.key(key, &state, 80).unwrap();
        }
        workbench.key(":", &state, 80).unwrap();
        workbench
            .paste("git.commit-files.yank-absolute-path", &state)
            .unwrap();
        let effects = workbench.key("Enter", &state, 80).unwrap();
        let [
            Effect::Command(CommandAction::Invoke {
                target: CommandTarget::Page { input, .. },
                name,
                ..
            }),
        ] = effects.as_slice()
        else {
            panic!("yank did not invoke the Git command");
        };
        assert_eq!(name, "git.commit-files.yank-absolute-path");
        assert_eq!(input.register, expected, "{keys:?}");
    }
}
