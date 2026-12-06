use super::*;
use zess_filter::QueryKind;

#[test]
fn rooted_paths_restrict_each_matcher_to_the_workspace_subtree() {
    for (kind, text) in [
        (QueryKind::Plain, "./client/src codec"),
        (QueryKind::Glob, "./client/src **/*.rs"),
        (QueryKind::Regex, r"./client/src ^client/src/.*\.rs$"),
        (QueryKind::Plain, "./client/src/"),
    ] {
        let query = Query {
            kind,
            text: text.into(),
        };
        let filter = PathFilter::compile(&query, Case::Sensitive).unwrap();
        assert_eq!(filter.scope(), Some("client/src"));
        assert!(!filter.is_empty());
        assert!(filter.is_match("client/src/codec.rs"));
        assert!(!filter.is_match("client/src2/codec.rs"));
        assert!(!filter.is_match("server/src/codec.rs"));
        assert!(filter.contains_scope("client"));
        assert!(!filter.contains_scope("client/s"));
        assert!(filter.query() == &query);
    }
}

#[test]
fn quoted_path_scope_preserves_regex_and_the_matchers_whitespace() {
    let source = r#""./client[one] files"  codec\.rs$"#;
    let filter = PathFilter::compile(
        &Query {
            kind: QueryKind::Regex,
            text: source.into(),
        },
        Case::Sensitive,
    )
    .unwrap();
    assert_eq!(filter.source(), source);
    assert!(filter.is_match("client[one] files/new codec.rs"));
    assert!(!filter.is_match("client[one] files/new-codec.rs"));
    assert_eq!(
        filter
            .match_ranges("client[one] files/new codec.rs")
            .as_slice(),
        std::slice::from_ref(&(21..30))
    );
}

#[test]
fn path_filters_keep_unrooted_queries_as_matcher_input() {
    let filter = PathFilter::compile(
        &Query {
            kind: QueryKind::Plain,
            text: "/src".into(),
        },
        Case::Sensitive,
    )
    .unwrap();
    assert_eq!(filter.scope(), None);
    assert!(filter.is_match("client/src/codec.rs"));
    assert!(!filter.is_match("src/codec.rs"));
}
