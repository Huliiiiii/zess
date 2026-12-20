use super::{Axis, Direction, DocumentPanes, Rect, SplitRatio};

#[test]
fn restoring_a_weighted_split_keeps_its_share_of_an_evenly_divided_row() {
    let mut panes = DocumentPanes::new(1, 10);
    let (_, middle) = panes.split(Axis::Vertical);
    let (_, right) = panes.split(Axis::Vertical);
    let (_, sidebar) =
        panes.split_at_with_ratio(middle.view_id, Direction::Left, SplitRatio::new(1, 3));
    let saved = serde_json::to_string(&panes).unwrap();
    let mut panes: DocumentPanes = serde_json::from_str(&saved).unwrap();
    let area = Rect {
        x: 0,
        y: 0,
        width: 245,
        height: 24,
    };
    let columns = |panes: &DocumentPanes| {
        panes
            .rectangles(area)
            .into_iter()
            .map(|(pane, rect)| (pane.view_id, rect.x, rect.width))
            .collect::<Vec<_>>()
    };
    let expected = [
        (1, 0, 81),
        (sidebar.view_id, 82, 20),
        (middle.view_id, 103, 60),
        (right.view_id, 164, 81),
    ];
    assert_eq!(columns(&panes), expected);

    let position = panes.pane_position(sidebar.view_id);
    panes.close(sidebar.view_id);
    assert_eq!(
        columns(&panes),
        [
            (1, 0, 81),
            (middle.view_id, 82, 81),
            (right.view_id, 164, 81)
        ]
    );
    panes.restore_pane(position);
    assert_eq!(columns(&panes), expected);
}

#[test]
fn restoring_a_pane_preserves_later_splits_and_focus_in_its_sibling() {
    let mut panes = DocumentPanes::new(1, 10);
    let (_, right) = panes.split(Axis::Vertical);
    panes.activate_buffer(20);
    let (_, bottom) = panes.split(Axis::Horizontal);
    panes.activate_buffer(30);
    let mut nested = panes.clone();
    nested.split(Axis::Vertical);

    for mut panes in [panes, nested] {
        let mut expected = panes.clone();
        expected.split_at(bottom.view_id, Direction::Down);
        expected.activate_buffer(40);

        let position = panes.pane_position(right.view_id);
        panes.close(right.view_id);
        panes.split_at(bottom.view_id, Direction::Down);
        panes.activate_buffer(40);

        assert_eq!(panes.restore_pane(position), right.view_id);
        assert_eq!(panes, expected);
    }
}

#[test]
fn split_at_focuses_the_new_neighbor_of_an_inactive_pane() {
    let area = Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 24,
    };
    for direction in [
        Direction::Left,
        Direction::Right,
        Direction::Up,
        Direction::Down,
    ] {
        let mut panes = DocumentPanes::new(1, 10);
        let (original, _) = panes.split(Axis::Vertical);
        panes.activate_buffer(20);

        let (source, new) = panes.split_at(original.view_id, direction);

        assert_eq!(source, original);
        assert_eq!(new.buffer_id, original.buffer_id);
        assert_eq!(panes.active(), new);
        assert_eq!(
            panes.neighbor(original.view_id, direction, area),
            Some(new.view_id)
        );
    }
}
