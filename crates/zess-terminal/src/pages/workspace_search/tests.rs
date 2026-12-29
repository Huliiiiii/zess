use serde_json::json;
use zess_filter::{Query, QueryKind};
use zess_plugin::{PluginOutput, SearchMatch};
use zess_protocol::{
    ClientMessage,
    resource::{ResourceRequest, ResourceUpdate},
};
use zess_ui::Display;

use super::*;
use crate::editor::filter::{FilterExit, FilterTarget};

fn result(
    start: Option<SearchCursor>,
    lines: &[(usize, &str)],
    next: Option<SearchCursor>,
) -> SearchPage {
    SearchPage {
        start,
        next,
        matches: lines
            .iter()
            .map(|&(line, text)| SearchMatch {
                path: "file.txt".into(),
                line,
                ranges: std::iter::once(0..6).collect(),
                text: text.into(),
            })
            .collect(),
    }
}

fn publish(pages: &mut Pages, generation: u64, result: SearchPage) {
    pages.apply(ResourceUpdate {
        kind: zess_protocol::resource::ResourceUpdateKind::default(),
        subscription_id: pages.subscription().unwrap(),
        generation,
        document_scoped: false,
        output: PluginOutput {
            display: Some(Display {
                title: "Workspace search".into(),
                ..Display::default()
            }),
            workspace_search: Some(SearchPageUpdate::Ready(result)),
            ..PluginOutput::default()
        },
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        document: None,
        metadata: None,
    });
}

fn visible(pages: &Pages) -> Vec<&str> {
    pages
        .stack
        .last()
        .unwrap()
        .display
        .rows
        .iter()
        .map(|row| row.id.as_str())
        .collect()
}

#[test]
fn loaded_search_results_filter_and_page_without_requesting_them_again() {
    let mut pages = Pages::default();
    pages.resize(80, 20);
    pages.open("workspace-search", json!({"pattern": "needle"}));
    assert!(
        matches!(pages.take_requests().as_slice(), [ClientMessage::Resource {
        request: ResourceRequest::Subscribe { source, .. },
    }] if source.argument == json!({"pattern": "needle"}))
    );
    let second = SearchCursor {
        column: None,
        path: "file.txt".into(),
        line: 5,
    };
    publish(
        &mut pages,
        0,
        result(
            None,
            &[(0, "needle a"), (1, "needle b")],
            Some(second.clone()),
        ),
    );
    assert!(pages.command("data.move-down", 1));
    assert_eq!(pages.primary_item(), Some("file.txt:1"));

    assert!(pages.begin_filter() == Query::default());
    pages
        .set_filter(&Query {
            kind: QueryKind::Plain,
            text: "needle a".into(),
        })
        .unwrap();
    assert_eq!(visible(&pages), ["file.txt:0"]);
    pages.finish_filter(FilterExit::Cancel);
    assert_eq!(visible(&pages), ["file.txt:0", "file.txt:1"]);
    assert_eq!(pages.primary_item(), Some("file.txt:1"));
    assert!(pages.take_requests().is_empty());

    assert!(pages.command("workspace-search.next-page", 1));
    let messages = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    input,
                    event: ResourceEvent::SearchNextPage { start },
                    ..
                },
        },
    ] = messages.as_slice()
    else {
        panic!("expected one request for the unseen search page");
    };
    assert_eq!(start, &second);
    publish(
        &mut pages,
        input.generation,
        result(Some(second), &[(5, "needle c"), (6, "needle d")], None),
    );
    assert_eq!(visible(&pages), ["file.txt:5", "file.txt:6"]);
    assert_eq!(pages.primary_item(), Some("file.txt:5"));

    assert!(pages.command("workspace-search.previous-page", 1));
    assert_eq!(visible(&pages), ["file.txt:0", "file.txt:1"]);
    assert_eq!(pages.primary_item(), Some("file.txt:1"));
    assert!(pages.command("workspace-search.next-page", 1));
    assert_eq!(visible(&pages), ["file.txt:5", "file.txt:6"]);
    assert!(pages.take_requests().is_empty());
    assert!(pages.command("workspace-search.open", 1));
    assert!(
        matches!(pages.take_actions().as_slice(), [CommandAction::Request {
        request: HostRequest::OpenFile { path, line: 5 }, ..
    }] if path == "file.txt")
    );
}

#[test]
fn refreshing_search_replaces_visited_pages_with_the_new_first_page() {
    let mut pages = Pages::default();
    pages.open("workspace-search", json!({"pattern": "needle"}));
    pages.take_requests();
    let second = SearchCursor {
        column: None,
        path: "file.txt".into(),
        line: 5,
    };
    publish(
        &mut pages,
        0,
        result(None, &[(0, "needle a")], Some(second.clone())),
    );
    assert!(pages.command("workspace-search.next-page", 1));
    let messages = pages.take_requests();
    let [
        ClientMessage::Resource {
            request: ResourceRequest::Update { input, .. },
        },
    ] = messages.as_slice()
    else {
        panic!("expected an unseen page request");
    };
    publish(
        &mut pages,
        input.generation,
        result(Some(second.clone()), &[(5, "needle b")], None),
    );

    assert!(pages.command("data.refresh", 1));
    let messages = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    input: refresh,
                    event: ResourceEvent::Refresh,
                    ..
                },
        },
    ] = messages.as_slice()
    else {
        panic!("expected one refresh request");
    };
    publish(
        &mut pages,
        input.generation,
        result(Some(second), &[(5, "stale result")], None),
    );
    assert_eq!(visible(&pages), ["file.txt:5"]);

    let new_cursor = SearchCursor {
        column: None,
        path: "file.txt".into(),
        line: 20,
    };
    publish(
        &mut pages,
        refresh.generation,
        result(None, &[(10, "needle updated")], Some(new_cursor.clone())),
    );
    assert_eq!(visible(&pages), ["file.txt:10"]);
    assert!(pages.command("workspace-search.previous-page", 1));
    assert!(pages.take_requests().is_empty());
    assert!(pages.command("workspace-search.next-page", 1));
    assert!(
        matches!(pages.take_requests().as_slice(), [ClientMessage::Resource {
        request: ResourceRequest::Update { event: ResourceEvent::SearchNextPage { start }, .. },
    }] if start == &new_cursor)
    );
}
