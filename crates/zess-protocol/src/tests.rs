use super::*;

#[test]
fn fragmented_code_action_preview_preserves_change_text_and_identity() {
    let preview = CodeActionPreview {
        files: vec![CodeActionPreviewFile {
            path: "lib.rs".into(),
            modified_before_edit: true,
            changes: vec![CodeActionChange {
                id: CodeActionChangeId(0),
                original_line: 4,
                modified_line: 4,
                context_before: "fn main() {\r\n".into(),
                removed: "    old();\r\n".into(),
                added: "    display(\"候補\");\r\n".repeat(32),
                context_after: "}".into(),
            }],
        }],
        command: Some("finish".into()),
    };
    let message = ServerMessage::CodeActionPreview {
        menu: CodeActionMenuId(5),
        preview: CodeActionPreviewId(17),
        result: Ok(preview.clone()),
    };
    let json = serde_json::to_string(&message).unwrap();
    let mut stream = chunks::MessageStream::default();
    let mut parts = chunks::json_parts(&json, 512);
    let (first, last) = parts.next().unwrap();
    assert!(!last);
    assert!(stream.server(first.into(), last).unwrap().is_none());
    let Some(ServerMessage::CodeActionPreview {
        menu: CodeActionMenuId(5),
        preview: CodeActionPreviewId(17),
        result: Ok(actual),
    }) = parts.find_map(|(part, last)| stream.server(part.into(), last).unwrap())
    else {
        panic!("expected the complete preview");
    };
    assert_eq!(actual, preview);
}

#[test]
fn pane_stacks_roundtrip_through_save_workspace_view_and_attached_messages() {
    use workspace_view::{DocumentViewState, Layer, LayerContent, ProjectPosition, WorkspaceView};

    let saved = WorkspaceView {
        stacks: [(
            7,
            vec![
                Layer {
                    id: 3,
                    temporary: true,
                    content: LayerContent::Document {
                        buffer_id: 42,
                        position: None,
                    },
                },
                Layer {
                    id: 4,
                    temporary: false,
                    content: LayerContent::ProjectDiff {
                        buffer_ids: vec![42],
                        position: ProjectPosition {
                            documents: [(
                                42,
                                DocumentViewState {
                                    ranges: vec![],
                                    primary: 0,
                                    mode: "normal".into(),
                                    scroll: 1,
                                    horizontal_scroll: 0,
                                    wrapped_anchor: None,
                                },
                            )]
                            .into(),
                            ..Default::default()
                        },
                    },
                },
            ],
        )]
        .into(),
        ..Default::default()
    };
    let request = ClientMessage::SaveWorkspaceView {
        view: saved.clone(),
    };
    let bytes = serde_json::to_vec(&request).unwrap();
    let ClientMessage::SaveWorkspaceView { view } = serde_json::from_slice(&bytes).unwrap() else {
        unreachable!()
    };
    let reply = ServerMessage::Attached {
        server_instance: ServerInstanceId("server".into()),
        context_epoch: 2,
        workspace_view: Some(view),
        documents: Vec::new(),
    };
    let bytes = serde_json::to_vec(&reply).unwrap();
    let ServerMessage::Attached { workspace_view, .. } = serde_json::from_slice(&bytes).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(workspace_view, Some(saved));
}

#[test]
fn page_source_encodes_and_decodes_the_plugin_kind_as_a_string() {
    let payload = serde_json::json!({
        "kind": "plugin/候補",
        "argument": {"root": "work"}
    });
    let source: resource::PageSource = serde_json::from_value(payload.clone()).unwrap();
    assert_eq!(source.kind.as_str(), "plugin/候補");
    assert_eq!(serde_json::to_value(source).unwrap(), payload);
}

#[test]
fn attachment_messages_without_initial_documents_still_decode() {
    let attach = r#"{"type":"attach","expected_session":null,"client_id":"client",
        "width":80,"height":24,"files":[]}"#;
    let attached = r#"{"type":"attached","server_instance":"server","context_epoch":1,
        "workspace_view":null}"#;
    assert!(matches!(
        serde_json::from_str(attach).unwrap(),
        ClientMessage::Attach {
            initial_documents: false,
            ..
        }
    ));
    assert!(matches!(
        serde_json::from_str(attached).unwrap(),
        ServerMessage::Attached { documents, .. } if documents.is_empty()
    ));
}

#[test]
fn protocol_compatibility_depends_only_on_the_protocol_version() {
    let local = VersionInfo::new("local-build");
    local
        .check_compatible(&VersionInfo::new("different-build"))
        .unwrap();

    for protocol_version in [local.protocol_version - 1, local.protocol_version + 1] {
        let incompatible = VersionInfo {
            protocol_version,
            build_id: local.build_id.clone(),
        };
        let error = local.check_compatible(&incompatible).unwrap_err();
        assert_eq!(error.expected, local);
        assert_eq!(error.actual, incompatible);
    }
}

#[test]
fn hello_advertises_protocol_version_and_build_id() {
    let version = VersionInfo::new("current-build");
    let expected = serde_json::json!({
        "type": "hello",
        "protocol_version": PROTOCOL_VERSION,
        "build_id": "current-build",
    });
    assert_eq!(
        serde_json::to_value(ClientMessage::Hello {
            version: version.clone(),
        })
        .unwrap(),
        expected,
    );
    assert_eq!(
        serde_json::to_value(ServerMessage::Hello { version }).unwrap(),
        expected,
    );
}

#[test]
fn messages_from_legacy_peers_preserve_the_build_id_for_a_protocol_mismatch() {
    let hello = r#"{"type":"hello","build_id":"legacy-build"}"#;
    let ClientMessage::Hello { version: client } = serde_json::from_str(hello).unwrap() else {
        panic!("expected client hello")
    };
    let ServerMessage::Hello { version: server } = serde_json::from_str(hello).unwrap() else {
        panic!("expected server hello")
    };
    let ServerMessage::Status {
        version: status, ..
    } = serde_json::from_str(
        r#"{"type":"status","build_id":"legacy-build","session_id":"id","name":null,
            "server_instance":"server","state_revision":0,"pid":42,"workspace":"/work",
            "attached":false,"modified":false}"#,
    )
    .unwrap()
    else {
        panic!("expected server status")
    };

    assert!(client.check_compatible(&server).is_err());

    let local = VersionInfo::new("current-build");
    for peer in [client, server, status] {
        let error = local.check_compatible(&peer).unwrap_err();
        assert_eq!(error.actual.protocol_version, 0);
        assert_eq!(error.actual.build_id, "legacy-build");
    }
}

#[test]
fn applying_a_delta_updates_text_and_selection_together() {
    fn snapshot(text: &str, cursor: usize) -> SessionSnapshot {
        SessionSnapshot {
            views: vec![ViewSnapshot {
                text_metrics: None,
                statusline: None,
                options: None,
                key_scopes: vec!["global".into(), "text".into()],
                command_buffer_kind: None,
                view_id: 1,
                buffer_id: 2,
                kind: "text".into(),
                title: "note".into(),
                header: String::new(),
                tabs: Vec::new(),
                loading: false,
                column_alignment: zess_ui::ColumnAlignment::default(),
                right_inset: 0,
                version: Some(1),
                mode: "normal".into(),
                content: ViewContent::Text {
                    lines: vec![VisibleTextLine {
                        line: 0,
                        first_char: 0,
                        first_column: 0,
                        end_of_line: true,
                        highlights: vec![],
                        text: text.into(),
                    }],
                },
                selection: ViewSelection::Text {
                    ranges: vec![TextRange {
                        anchor: cursor,
                        head: cursor,
                    }],
                    primary: 0,
                },
                scroll: 0,
                horizontal_scroll: 0,
            }],
            ..SessionSnapshot::default()
        }
    }
    let mut state = snapshot("old", 2);
    let next = snapshot("updated", 6);
    SessionDelta::between(&state, &next).apply(&mut state);
    let ViewContent::Text { lines } = &state.views[0].content else {
        panic!("expected document text")
    };
    assert_eq!(lines[0].text, "updated");
    assert_eq!(
        state.views[0].selection,
        ViewSelection::Text {
            ranges: vec![TextRange { anchor: 6, head: 6 }],
            primary: 0
        }
    );
}

#[test]
fn buffer_summary_advertises_only_supported_language_server_capabilities() {
    for (field, expected) in [
        (None, (false, false, false)),
        (Some("definition_supported"), (true, false, false)),
        (Some("code_action_supported"), (false, true, false)),
        (Some("inlay_hints_supported"), (false, false, true)),
    ] {
        let wire = {
            let mut wire = serde_json::json!({
                "id": 1,
                "kind": { "kind": "text", "path": "main.rs" },
                "modified": false,
            });
            if let Some(field) = field {
                wire[field] = true.into();
            }
            wire
        };

        let summary: BufferSummary = serde_json::from_value(wire.clone()).unwrap();
        let lsp = &summary.lsp;
        assert_eq!((lsp.definition, lsp.code_action, lsp.inlay_hints), expected);
        assert_eq!(serde_json::to_value(summary).unwrap(), wire);
    }
}
