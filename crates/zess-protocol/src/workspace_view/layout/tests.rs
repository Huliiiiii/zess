use super::{Axis, Direction, DocumentPanes, Rect};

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
