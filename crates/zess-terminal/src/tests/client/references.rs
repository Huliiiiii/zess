use super::*;
use zess_protocol::{
    DocumentRanges, GOTO_REFERENCES_COMMAND, REFERENCES_KEY_SCOPE,
    resource::{
        PositionEncoding, ReferenceLocation, ResourceRequest, ResourceUpdate, ResourceUpdateKind,
        ResultCursor, ResultLocations,
    },
    workspace_view::{LayerContent, ResultSource},
};

fn initial() -> (Vec<ServerMessage>, DocumentSnapshot) {
    let ServerMessage::Document(DocumentEvent::Snapshot(mut source)) = document_contents() else {
        unreachable!()
    };
    source.path = Some("src/main.rs".into());
    source.text = "foo()".into();
    let mut state = view_state(
        BufferKind::Text {
            path: source.path.clone(),
        },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.buffers[0].language.references = true;
    let mut other = source.clone();
    other.buffer_id = 8;
    other.path = Some("src/lib.rs".into());
    other.text = "fn foo() {}".into();
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: other.path.clone(),
        },
        ..state.buffers[0].clone()
    });
    state.workspace.buffers.push(8);

    let mut registry = Registry::<()>::default();
    registry.register_action(
        GOTO_REFERENCES_COMMAND,
        "Go to references",
        zess_plugin::CommandScope::focused(&[REFERENCES_KEY_SCOPE]),
        CommandImplementation::Native,
    );
    for (key, command) in [
        ("]", "project-results.next-page"),
        ("[", "project-results.previous-page"),
    ] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::focused(&["project-results"]),
            CommandImplementation::Native,
        );
        registry.binding("project-results", "normal", &[key, "s"], command);
    }
    for (mode, key, command) in [("normal", "i", "insert"), ("insert", "Esc", "escape")] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::focused(&["text"]),
            CommandImplementation::Native,
        );
        registry.binding("text", mode, &[key], command);
    }
    registry.binding(
        REFERENCES_KEY_SCOPE,
        "normal",
        &["g", "r"],
        GOTO_REFERENCES_COMMAND,
    );
    (
        vec![
            attached(),
            snapshot_with_bindings(1, state, registry.binding_catalog()),
            ServerMessage::Document(DocumentEvent::Snapshot(source)),
        ],
        other,
    )
}

fn locations() -> Vec<ReferenceLocation> {
    [("src/main.rs", 0), ("src/lib.rs", 3)]
        .map(|(path, column)| ReferenceLocation {
            path: path.into(),
            start: (0, column),
            end: (0, column + 3),
            encoding: PositionEncoding::Utf16,
        })
        .into()
}

fn documents() -> Vec<DocumentRanges> {
    [(7, 0..3), (8, 3..6)]
        .map(|(buffer_id, range)| DocumentRanges {
            buffer_id,
            version: 1,
            modified_before_edit: false,
            ranges: std::iter::once(range).collect(),
        })
        .into()
}

fn reply(
    message: ClientMessage,
    other: &DocumentSnapshot,
    paginate: bool,
) -> Option<ServerMessage> {
    match message {
        ClientMessage::Resource {
            request:
                ResourceRequest::ResolveResults {
                    request_id,
                    locations: ResultLocations::References(requested),
                },
        } => {
            let (resolved, next) = if !paginate {
                assert_eq!(requested, locations());
                (documents(), None)
            } else if requested == locations() {
                (documents()[..1].to_vec(), Some(ResultCursor::References(1)))
            } else {
                assert_eq!(requested, locations()[1..]);
                (documents()[1..].to_vec(), None)
            };
            Some(ServerMessage::Resource {
                update: ResourceUpdate {
                    kind: ResourceUpdateKind::ResultDocuments {
                        request_id,
                        outcome: Ok(resolved),
                        next,
                    },
                    subscription_id: request_id,
                    generation: 0,
                    document_scoped: false,
                    output: Default::default(),
                    cache: Default::default(),
                    document: None,
                    metadata: None,
                },
            })
        }
        ClientMessage::Document(DocumentRequest::Read { buffer_id: 8 }) => Some(
            ServerMessage::Document(DocumentEvent::Snapshot(other.clone())),
        ),
        ClientMessage::Document(
            DocumentRequest::Edit {
                buffer_id,
                sequence,
                ..
            }
            | DocumentRequest::History {
                buffer_id,
                sequence,
                ..
            },
        ) => Some(ServerMessage::Document(DocumentEvent::Applied {
            buffer_id,
            sequence,
            version: 2,
            modified: true,
        })),
        _ => None,
    }
}

enum Navigation {
    None,
    RoundTrip,
    EditBeforePaging,
}

fn request(outcome: CommandOutcome, navigation: Navigation) -> Vec<ClientMessage> {
    let (initial, other) = initial();
    let phase = Arc::new(Phase::default());
    let paginate = !matches!(navigation, Navigation::None);
    let mut events = VecDeque::from([key(KeyCode::Char('g')), key(KeyCode::Char('r'))]);
    events.resize(7, None);
    if paginate {
        if matches!(navigation, Navigation::EditBeforePaging) {
            events.extend([
                key(KeyCode::Char('i')),
                key(KeyCode::Char('X')),
                key(KeyCode::Esc),
            ]);
            events.resize(12, None);
        }
        events.extend([key(KeyCode::Char(']')), key(KeyCode::Char('s'))]);
        events.resize(15, None);
        events.extend([key(KeyCode::Char('[')), key(KeyCode::Char('s'))]);
    }
    // The final key queues a request. Let the client receive the response and
    // publish its workspace view before the exit notification ends the loop.
    events.resize(events.len() + 3, None);
    let mut stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, initial),
            (4, vec![completed(1, outcome)]),
            (events.len(), vec![ServerMessage::Exited]),
        ],
        None,
    );
    stream.reply = Box::new(move |message| reply(message, &other, paginate));
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();
    let sent = messages(&output);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Command {
            request_id: RequestId(1),
            action: CommandAction::GotoReferences {
                buffer_id: 7,
                row: 0,
                column: 0,
            },
            ..
        }
    )));
    sent
}

#[test]
fn a_single_reference_jumps_to_the_character_in_the_loaded_file() {
    let sent = request(
        CommandOutcome::DefinitionFound {
            source_buffer_id: 7,
            source_version: 1,
            buffer_id: 8,
            position: 3,
            version: 1,
        },
        Navigation::None,
    );
    assert!(sent.iter().any(|message| {
        let ClientMessage::SaveWorkspaceView { view } = message else {
            return false;
        };
        view.stacks.values().any(|layers| {
            matches!(layers.last().map(|layer| &layer.content),
                Some(LayerContent::Document {
                    buffer_id: 8,
                    position: Some(position),
                }) if position.ranges == [zess_protocol::TextRange { anchor: 3, head: 4 }])
        })
    }));
}

#[test]
fn multiple_references_transfer_document_ownership_to_the_results_layer_before_release() {
    let sent = request(
        CommandOutcome::ReferencesFound {
            source_buffer_id: 7,
            source_version: 1,
            locations: locations(),
        },
        Navigation::None,
    );
    let stack = sent
        .iter()
        .position(|message| {
            matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::StackDocuments { buffers },
                } if buffers == &[7, 8]
            )
        })
        .unwrap();
    let release = sent
        .iter()
        .position(|message| {
            matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::ReleaseResults { .. },
                }
            )
        })
        .unwrap();
    assert!(stack < release);
    assert!(sent.iter().any(|message| {
        let ClientMessage::SaveWorkspaceView { view } = message else {
            return false;
        };
        view.stacks.values().any(|layers| {
            matches!(layers.last().map(|layer| &layer.content),
                Some(LayerContent::Results {
                    source: ResultSource::References(pages),
                    documents: saved,
                    ..
                }) if pages.locations == locations() && saved == &documents())
        })
    }));
}

#[test]
fn returning_to_the_first_reference_page_reuses_the_same_layer() {
    let sent = request(
        CommandOutcome::ReferencesFound {
            source_buffer_id: 7,
            source_version: 1,
            locations: locations(),
        },
        Navigation::RoundTrip,
    );
    let mut visits = sent
        .iter()
        .filter_map(|message| {
            let ClientMessage::SaveWorkspaceView { view } = message else {
                return None;
            };
            let layer = view.stacks.get(&3)?.last()?;
            let LayerContent::Results {
                source: ResultSource::References(pages),
                documents,
                ..
            } = &layer.content
            else {
                return None;
            };
            Some((layer.id, pages.start, documents.first()?.buffer_id))
        })
        .collect::<Vec<_>>();
    visits.dedup();
    let id = visits
        .first()
        .expect("a reference page should have been saved")
        .0;
    assert_eq!(visits, [(id, 0, 7), (id, 1, 8), (id, 0, 7)]);
}

#[test]
fn editing_before_a_reference_prevents_paging_with_the_old_coordinates() {
    let sent = request(
        CommandOutcome::ReferencesFound {
            source_buffer_id: 7,
            source_version: 1,
            locations: locations(),
        },
        Navigation::EditBeforePaging,
    );
    assert!(sent.iter().any(|message| {
        let ClientMessage::SaveWorkspaceView { view } = message else {
            return false;
        };
        view.stacks.values().any(|layers| {
            matches!(layers.last().map(|layer| &layer.content),
                Some(LayerContent::Results {
                    source: ResultSource::References(pages),
                    documents,
                    ..
                }) if pages.versions.get(&7) == Some(&1)
                    && documents[0].version == 2
                    && documents[0].ranges[0] == (1..4))
        })
    }));
    assert_eq!(
        sent.iter()
            .filter(|message| matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::ResolveResults { .. },
                }
            ))
            .count(),
        1,
    );
}
