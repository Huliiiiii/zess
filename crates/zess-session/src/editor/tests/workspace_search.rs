use super::*;
use zess_plugin::{SearchPage, SearchPageUpdate};
use zess_protocol::resource::{PageId, PageInput, PageSource, ResourceEvent, ResourceRequest};

fn receive_search_page(session: &mut Session, generation: u64) -> SearchPage {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        session.tick();
        for update in session.take_resource_updates() {
            let Some(SearchPageUpdate::Ready(page)) = update.output.workspace_search else {
                continue;
            };
            assert_eq!(update.generation, generation);
            assert_eq!(
                update.output.display.unwrap().rows,
                [] as [zess_ui::DisplayRow; 0]
            );
            return page;
        }
        assert!(
            Instant::now() < deadline,
            "search did not publish a result page"
        );
        thread::yield_now();
    }
}

#[test]
fn search_subscription_resumes_at_the_next_character_range_within_a_long_line() {
    let fixture = Fixture::new();
    fixture.write(
        "query.txt",
        &format!("{}🦀Needle 界needle\r\n\r\n", "针".repeat(999)),
    );
    let mut session = fixture.session(&[]);
    let mut input = PageInput {
        generation: 0,
        selection: zess_plugin::ItemSelection::default(),
        register: None,
        mode: "normal".into(),
        filter: None,
        source_buffer: None,
        width: 80,
        active: true,
        preview_width: 40,
        preview_height: 19,
    };
    let subscription_id = 7;
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id,
        page_id: PageId {
            context_epoch: 0,
            sequence: 7,
        },
        clone_from: None,
        source: PageSource {
            kind: "workspace-search".into(),
            argument: json!({"pattern": "针|needle|^$"}),
        },
        input: input.clone(),
    });
    let first = receive_search_page(&mut session, input.generation);
    assert!(first.start.is_none());
    let [line] = first.matches.as_slice() else {
        panic!("the first thousand results share one line")
    };
    assert_eq!(line.ranges.len(), 1000);
    assert_eq!(&line.ranges[998..], &[998..999, 1000..1006]);
    assert_eq!(line.text, format!("{}…", "针".repeat(512)));
    let start = first
        .next
        .expect("the first line contains more matches than one page can hold");
    assert_eq!((start.line, start.column), (0, Some(1008)));

    input.generation += 1;
    let generation = input.generation;
    session.handle_resource(ResourceRequest::Update {
        subscription_id,
        input,
        event: ResourceEvent::SearchNextPage {
            start: start.clone(),
        },
    });
    let last = receive_search_page(&mut session, generation);
    assert_eq!(last.start, Some(start));
    let [found, blank] = last.matches.as_slice() else {
        panic!("expected the remaining match and the empty line")
    };
    assert_eq!((&*found.path, found.line), ("query.txt", 0));
    assert_ne!(line.id(), found.id());
    assert_eq!(found.ranges.as_slice(), std::slice::from_ref(&(1008..1014)));
    assert_eq!((blank.line, &*blank.text), (1, ""));
    assert_eq!(blank.ranges.as_slice(), std::slice::from_ref(&(0..0)));
    assert!(last.next.is_none());
}

#[test]
fn workspace_search_from_files_opens_the_selected_matching_line() {
    let fixture = Fixture::new();
    fixture.write(".gitignore", "ignored.txt\n");
    fixture.write("ignored.txt", "needle 3\n");
    fixture.write("needle 4.txt", "a filename match only\n");
    fs::create_dir(fixture.0.join(".git")).unwrap();
    fixture.write(".git/hidden.txt", "needle 5\n");
    let matched = fixture.write("found.txt", "Needle 1\r\nnot a match\r\nneedle 2\r\n");
    fs::write(fixture.0.join("binary.txt"), b"needle 3\n\0binary").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);

    session.input("/");
    assert_eq!(prompt_text(&mut session), "filter:");
    session.input("Esc");

    session.input("space");
    session.input("/");
    for character in "^needle [0-9$".chars() {
        session.input(&character.to_string());
    }
    session.input("Left");
    session.input("]");
    assert_eq!(prompt_text(&mut session), "workspace search:^needle [0-9]$");
    session.input("Enter");
    settle(&mut session);

    let rows = &session.client_state.views[&session.client_state.focus]
        .location
        .display
        .rows;
    assert_eq!(
        rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["found.txt:1  Needle 1", "found.txt:3  needle 2"]
    );
    session.input("Down");
    session.input("Enter");
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    let Buffer::Text(text) = &session.buffers[&buffer] else {
        panic!("expected to open the matching file");
    };
    assert_eq!(text.path(), Some(matched.as_path()));
    assert_eq!(text.view(view).cursor(), (2, 0));
}

#[test]
fn workspace_search_pages_through_matches_without_skipping_or_repeating_lines() {
    let fixture = Fixture::new();
    fixture.write("a.txt", &"needle\n".repeat(1001));
    fixture.write("b.txt", &format!("{}\0", "needle\n".repeat(1500)));
    fixture.write("c.txt", &"needle\n".repeat(999));
    let last = fixture.write("d.txt", &"needle\n".repeat(1000));
    let mut session = fixture.session(&[]);
    session.input("space");
    session.input("/");
    for character in "^needle$".chars() {
        session.input(&character.to_string());
    }
    session.input("Enter");
    settle(&mut session);

    let view = session.client_state.focus;
    let expected = [
        ("a.txt", 0..1000),
        ("a.txt", 1000..1001),
        ("c.txt", 0..999),
        ("d.txt", 0..1000),
    ]
    .into_iter()
    .flat_map(|(path, lines)| lines.map(move |line| format!("{path}:{line}")))
    .collect::<Vec<_>>();
    session.input("Down");

    for (index, expected) in expected.chunks(1000).enumerate() {
        let location = &session.client_state.views[&view].location;
        assert!(
            location
                .display
                .header
                .contains("workspace search:^needle$")
        );
        assert_eq!(location.display.header.contains("Next page"), index < 2);
        assert_eq!(location.display.rows.len(), expected.len());
        for (row, expected) in location.display.rows.iter().zip(expected) {
            assert_eq!(&row.id, expected);
        }
        if index == 0 {
            session.input("]");
            session.input("s");
            settle(&mut session);
            session.input("[");
            session.input("s");
            settle(&mut session);
            assert_eq!(
                session.client_state.views[&view]
                    .location
                    .selection
                    .primary
                    .as_deref(),
                Some("a.txt:1")
            );
        }
        session.input("]");
        session.input("s");
        settle(&mut session);
    }

    session.input("Down");
    session.input("Enter");
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    let Buffer::Text(text) = &session.buffers[&buffer] else {
        panic!("expected to open a match from the last search page");
    };
    assert_eq!(text.path(), Some(last.as_path()));
    assert_eq!(text.view(view).cursor(), (1, 0));
}

#[test]
fn closing_workspace_search_returns_to_the_git_sidebar() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    let origin = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;

    session.input("space");
    session.input("/");
    session.input("[");
    session.input("Enter");
    let prompt = session.snapshot().prompt.unwrap();
    assert_eq!(prompt.text, "[");
    assert!(prompt.error.is_some());

    session.input("Backspace");
    session.input("x");
    session.input("Enter");
    assert_eq!(
        session.command_buffer_kind(session.client_state.focus),
        Some("workspace-search")
    );
    session.input("Esc");
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        origin
    );
    assert!(session.snapshot().prompt.is_none());
}
