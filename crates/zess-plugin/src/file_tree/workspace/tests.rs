use zess_filter::{Case, Query, QueryKind};

use super::{FileEdit, PathFilter, WorkspaceFileEntry, workspace_file_row};

#[test]
fn scoped_matches_use_the_displayed_path_bytes_before_and_after_pending_delete() {
    let entry = WorkspaceFileEntry {
        path: "a b/目录/é.txt".into(),
        name: "é.txt".into(),
        directory: false,
    };

    for text in ["\"./a b\" 目录/é", "./ 目录/é"] {
        let filter = PathFilter::compile(
            &Query {
                kind: QueryKind::Plain,
                text: text.into(),
            },
            Case::Sensitive,
        )
        .unwrap();

        let row = workspace_file_row(&entry, 1, false, &filter, None, None);
        assert_eq!(row.text, "  é.txt");
        assert_eq!(row.matches.as_slice(), std::slice::from_ref(&(2..4)));

        let pending = workspace_file_row(&entry, 1, false, &filter, Some(&FileEdit::Delete), None);
        assert_eq!(pending.id, row.id);
        assert_eq!(pending.text, "  − a b/目录/é.txt [delete]");
        assert_eq!(pending.matches.as_slice(), std::slice::from_ref(&(10..19)));
        assert_eq!(pending.style, "error");
    }
}
