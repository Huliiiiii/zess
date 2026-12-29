use super::*;
use zess_protocol::{
    DocumentRanges,
    document::DocumentChange,
    resource::{
        PositionEncoding, ReferenceLocation, ResourceRequest, ResourceUpdateKind, ResultCursor,
        ResultLocations,
    },
};

fn receive(session: &mut Session) -> (Result<Vec<DocumentRanges>, String>, Option<ResultCursor>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        session.tick();
        for update in session.take_resource_updates() {
            if let ResourceUpdateKind::ResultDocuments {
                request_id: 7,
                outcome,
                next,
            } = update.kind
            {
                return (outcome, next);
            }
        }
        assert!(Instant::now() < deadline, "result request did not complete");
        thread::yield_now();
    }
}

#[test]
fn search_uses_unsaved_text_and_releases_only_documents_owned_by_the_page() {
    let fixture = Fixture::new();
    let live = fixture.write("a.txt", "before\r\n");
    let disk = fixture.write("b.txt", "🦀\r\n界Foo foo\n");
    let mut session = fixture.session(std::slice::from_ref(&live));
    let buffer_id = session.workspace_document_at(&live).unwrap();
    let (version, _) = session
        .edit_document(
            buffer_id,
            &[DocumentChange {
                start: 8,
                end: 8,
                insert: "🦀foo".into(),
            }],
            None,
        )
        .unwrap();
    session.handle_resource(ResourceRequest::ResolveResults {
        request_id: 7,
        locations: ResultLocations::Search {
            pattern: "foo".into(),
            start: None,
        },
    });
    let (documents, next) = receive(&mut session);
    let temporary = session.workspace_document_at(&disk).unwrap();
    let text = session.document(temporary).unwrap();
    assert_eq!(text.text(), "🦀\r\n界Foo foo\n");
    assert_eq!(
        documents.unwrap(),
        [
            DocumentRanges {
                buffer_id,
                version,
                modified_before_edit: true,
                ranges: std::iter::once(9..12).collect()
            },
            DocumentRanges {
                buffer_id: temporary,
                version: text.document_version(),
                modified_before_edit: false,
                ranges: vec![4..7, 8..11]
            },
        ]
    );
    let Some(ResultCursor::Search {
        next: None,
        matches,
    }) = next
    else {
        panic!("expected the complete search page")
    };
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].text, "🦀foo");
    session.handle_resource(ResourceRequest::StackDocuments {
        buffers: vec![buffer_id, temporary],
    });
    session.handle_resource(ResourceRequest::ReleaseResults { request_id: 7 });
    assert!(session.document(temporary).is_some());
    session.handle_resource(ResourceRequest::StackDocuments {
        buffers: Vec::new(),
    });
    assert!(session.document(temporary).is_none());
    assert!(!session.file_watches.contains_key(&temporary));
    assert_eq!(
        session.document(buffer_id).unwrap().text(),
        "before\r\n🦀foo"
    );
}

#[test]
fn references_use_negotiated_offsets_and_return_the_first_unloaded_file_index() {
    let fixture = Fixture::new();
    let locations = (0..33)
        .map(|index| ReferenceLocation {
            path: fixture.write(&format!("{index:02}.txt"), "🦀foo\nbar"),
            start: (0, 2),
            end: (1, 2),
            encoding: PositionEncoding::Utf16,
        })
        .collect();
    let mut session = fixture.session(&[]);
    session.handle_resource(ResourceRequest::ResolveResults {
        request_id: 7,
        locations: ResultLocations::References(locations),
    });
    let (documents, next) = receive(&mut session);
    let documents = documents.unwrap();
    assert_eq!(documents.len(), 32);
    assert!(matches!(next, Some(ResultCursor::References(32))));
    for (index, document) in documents.iter().enumerate() {
        let text = session.document(document.buffer_id).unwrap();
        assert_eq!(
            text.path().unwrap(),
            fixture.0.join(format!("{index:02}.txt"))
        );
        assert_eq!(document.ranges, std::iter::once(1..7).collect::<Vec<_>>());
    }
    assert!(
        session
            .workspace_document_at(&fixture.0.join("32.txt"))
            .is_none()
    );
    session.handle_resource(ResourceRequest::ReleaseResults { request_id: 7 });
    assert!(
        documents
            .iter()
            .all(|document| session.document(document.buffer_id).is_none())
    );
}

#[test]
fn stale_reference_page_does_not_install_partial_documents() {
    let fixture = Fixture::new();
    let first = fixture.write("a.txt", "name");
    let second = fixture.write("b.txt", "name");
    let mut session = fixture.session(std::slice::from_ref(&second));
    let locations = [first.clone(), second.clone()].map(|path| ReferenceLocation {
        path,
        start: (0, 0),
        end: (0, 4),
        encoding: PositionEncoding::Utf8,
    });
    session.handle_resource(ResourceRequest::ResolveResults {
        request_id: 7,
        locations: ResultLocations::References(locations.into()),
    });
    let id = session.workspace_document_at(&second).unwrap();
    session
        .edit_document(
            id,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: "prefix".into(),
            }],
            None,
        )
        .unwrap();
    assert!(receive(&mut session).0.is_err());
    assert!(session.workspace_document_at(&first).is_none());
    assert_eq!(session.document(id).unwrap().text(), "prefixname");
}
