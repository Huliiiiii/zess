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

#[test]
fn swapping_across_a_split_moves_only_the_two_views_and_keeps_focus() {
    let mut panes = DocumentPanes::new(1, 10);
    let (left, _) = panes.split_at_with_ratio(1, Direction::Right, SplitRatio::new(1, 3));
    panes.activate_buffer(20);
    let (top, _) = panes.split(Axis::Horizontal);
    panes.activate_buffer(30);
    let bottom = panes.active();
    let area = Rect {
        x: 2,
        y: 3,
        width: 81,
        height: 24,
    };

    panes.swap_direction(Direction::Left, area);

    assert_eq!(panes.active(), bottom);
    let positions = panes
        .rectangles(area)
        .into_iter()
        .map(|(pane, rect)| (pane, rect.x, rect.y, rect.width, rect.height))
        .collect::<Vec<_>>();
    assert_eq!(
        positions,
        [
            (bottom, 2, 3, 20, 24),
            (top, 23, 3, 60, 12),
            (left, 23, 15, 60, 12),
        ]
    );
}

#[test]
fn resizing_a_nested_column_keeps_the_other_dividers_in_place() {
    let mut panes = DocumentPanes::new(1, 10);
    panes.split(Axis::Vertical);
    panes.split(Axis::Vertical);
    panes.split(Axis::Horizontal);
    let area = Rect {
        x: 3,
        y: 2,
        width: 902,
        height: 24,
    };
    let sizes = |panes: &DocumentPanes, area| {
        panes
            .rectangles(area)
            .into_iter()
            .map(|(pane, rect)| (pane.view_id, rect.width, rect.height))
            .collect::<Vec<_>>()
    };

    panes.resize(Axis::Vertical, 7, area);
    panes.resize(Axis::Horizontal, -3, area);
    assert_eq!(
        sizes(&panes, area),
        [(1, 300, 24), (2, 293, 24), (3, 307, 15), (4, 307, 9),]
    );

    let saved = serde_json::to_string(&panes).unwrap();
    let mut panes: DocumentPanes = serde_json::from_str(&saved).unwrap();
    let taller = Rect { height: 48, ..area };
    assert_eq!(
        sizes(&panes, taller),
        [(1, 300, 48), (2, 293, 48), (3, 307, 30), (4, 307, 18),]
    );

    panes.equalize();
    assert_eq!(
        sizes(&panes, area),
        [(1, 300, 24), (2, 300, 24), (3, 300, 12), (4, 300, 12),]
    );
}

#[test]
fn resizing_a_column_leaves_room_for_each_pane_and_separator_on_the_other_side() {
    let mut panes = DocumentPanes::new(1, 10);
    panes.split(Axis::Vertical);
    panes.split(Axis::Vertical);
    panes.focus(1);
    let area = Rect {
        x: 0,
        y: 0,
        width: 61,
        height: 24,
    };
    let widths = |panes: &DocumentPanes, area| {
        panes
            .rectangles(area)
            .into_iter()
            .map(|(_, rect)| rect.width)
            .collect::<Vec<_>>()
    };

    panes.resize(Axis::Vertical, 11, area);
    assert_eq!(widths(&panes, area), [30, 14, 15]);

    panes.resize(Axis::Vertical, i32::MAX, area);
    assert_eq!(widths(&panes, area), [57, 1, 1]);
    assert_eq!(widths(&panes, Rect { width: 10, ..area }), [6, 1, 1]);

    panes.resize(Axis::Vertical, i32::MIN, area);
    assert_eq!(widths(&panes, area), [1, 29, 29]);
}

#[test]
fn an_evenly_divided_row_reserves_space_for_a_weighted_pair_on_either_side() {
    let area = Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 24,
    };
    for side in [Direction::Left, Direction::Right] {
        let mut panes = DocumentPanes::new(1, 10);
        let (_, right) = panes.split(Axis::Vertical);
        let (_, target) = panes.split_at(right.view_id, side);
        panes.split_at_with_ratio(target.view_id, Direction::Left, SplitRatio::new(1, 3));
        panes.focus(1);

        panes.resize(Axis::Vertical, 99, area);

        let columns = panes
            .rectangles(area)
            .into_iter()
            .map(|(_, rect)| (rect.x, rect.width))
            .collect::<Vec<_>>();
        assert_eq!(columns, [(0, 74), (75, 1), (77, 1), (79, 1)]);
    }
}
