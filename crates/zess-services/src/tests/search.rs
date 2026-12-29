use super::*;

#[test]
fn search_pages_limit_matching_documents_and_isolate_oversized_files_without_skipping_them() {
    let fixture = Fixture::new();
    let first: Vec<_> = (0..32).map(|index| format!("{index:02}.txt")).collect();
    for path in &first {
        fs::write(fixture.0.join(path), "needle").unwrap();
    }
    fs::write(fixture.0.join("a.txt"), "needle").unwrap();
    fs::write(
        fixture.0.join("b.txt"),
        format!("needle\n{}", "x".repeat(8 * 1024 * 1024)),
    )
    .unwrap();
    fs::write(fixture.0.join("c.txt"), "needle").unwrap();

    let mut services = fixture.services();
    let mut start = None;
    for expected in [
        first,
        vec!["a.txt".into()],
        vec!["b.txt".into()],
        vec!["c.txt".into()],
    ] {
        let mut task = services
            .start_query(QueryRequest::Search {
                pattern: "^needle".into(),
                start,
            })
            .unwrap();
        let QueryResult::Search { matches, next } = ready_query(&mut services, &mut task) else {
            panic!("expected a search result");
        };
        assert_eq!(
            matches
                .into_iter()
                .map(|found| found.path)
                .collect::<Vec<_>>(),
            expected
        );
        start = next;
    }
    assert!(start.is_none());
}
