use super::{Axis, Direction, DocumentPanes, Rect};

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
