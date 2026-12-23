use super::*;

fn feed(
    query: &mut BackgroundColorQuery,
    events: impl IntoIterator<Item = Event>,
) -> Poll<Option<Event>> {
    let mut events = events.into_iter();
    let result = query.poll_event(&mut || {
        events
            .next()
            .map_or(Poll::Pending, |event| Poll::Ready(Some(Ok(event))))
    });
    assert_eq!(events.next(), None);
    result.map(|event| event.transpose().unwrap())
}

#[test]
fn a_ready_reply_takes_precedence_over_an_expired_escape_timeout() {
    let bel = Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    for (payload, first, last, color) in [
        (
            "rgba:f/123/8080/0",
            Some(ESC),
            plain('\\'),
            Some([255, 18, 128]),
        ),
        ("rgb:ff/0/80", None, bel.clone(), Some([255, 0, 128])),
        ("rgb:00/abcde/ff", None, bel, None),
    ] {
        let mut query = BackgroundColorQuery::Waiting {
            prefix: VecDeque::from([ESC]),
            deadline: Some(Instant::now()),
            escape_until: Instant::now(),
        };
        assert_eq!(feed(&mut query, "]11;".chars().map(plain)), Poll::Pending);
        assert_eq!(
            feed(&mut query, payload.chars().map(plain).chain(first)),
            Poll::Pending
        );
        assert_eq!(feed(&mut query, [last]), Poll::Ready(None));
        assert_eq!(query.color(), color);
        assert_eq!(
            feed(&mut query, [plain('q')]),
            Poll::Ready(Some(plain('q')))
        );
    }
}

#[test]
fn an_unanswered_query_releases_ambiguous_keys_and_preserves_paste() {
    let mut query = BackgroundColorQuery::Waiting {
        prefix: VecDeque::from([ALT_BRACKET, plain('1')]),
        deadline: Some(Instant::now()),
        escape_until: Instant::now(),
    };
    assert_eq!(feed(&mut query, []), Poll::Ready(Some(ALT_BRACKET)));
    assert_eq!(feed(&mut query, []), Poll::Ready(Some(plain('1'))));
    assert_eq!(feed(&mut query, [ESC]), Poll::Ready(Some(ESC)));

    let paste = Event::Paste("]11;rgb:0/0/0\x07".into());
    assert_eq!(
        feed(&mut query, [ESC, paste.clone()]),
        Poll::Ready(Some(ESC))
    );
    assert_eq!(feed(&mut query, []), Poll::Ready(Some(paste)));
}
