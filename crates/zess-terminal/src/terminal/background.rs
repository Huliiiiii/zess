use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    task::Poll,
    time::{Duration, Instant},
};

use crossterm::{
    event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    style::Colored,
};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) enum BackgroundColorQuery {
    #[default]
    Idle,
    Waiting {
        prefix: VecDeque<Event>,
        deadline: Option<Instant>,
        escape_until: Instant,
    },
    Reading {
        payload: String,
        deadline: Instant,
    },
    Received(Option<[u8; 3]>),
}

impl BackgroundColorQuery {
    pub(super) fn request(&mut self, writer: &mut io::BufWriter<io::Stdout>) -> io::Result<()> {
        if matches!(self, Self::Idle)
            && writer.get_ref().is_terminal()
            && !Colored::ansi_color_disabled_memoized()
        {
            writer.write_all(b"\x1b]11;?\x1b\\")?;
            writer.flush()?;
            *self = Self::Waiting {
                prefix: VecDeque::new(),
                deadline: None,
                escape_until: Instant::now() + Duration::from_secs(1),
            };
        }
        Ok(())
    }

    pub(super) const fn color(&self) -> Option<[u8; 3]> {
        match self {
            Self::Received(color) => *color,
            _ => None,
        }
    }

    pub(super) fn poll_timeout(&self, timeout: Duration) -> Duration {
        match self {
            Self::Waiting {
                deadline: Some(deadline),
                ..
            }
            | Self::Reading { deadline, .. } => {
                timeout.min(deadline.saturating_duration_since(Instant::now()))
            }
            _ => timeout,
        }
    }

    // Crossterm 0.29 decodes OSC and ST as Alt+']' and Alt+'\\', or two
    // separate keys if a read ends at ESC. Keep the original events until
    // the full OSC 11 prefix distinguishes a reply from ordinary input.
    pub(super) fn poll_event(
        &mut self,
        next: &mut impl FnMut() -> Poll<Option<io::Result<Event>>>,
    ) -> Poll<Option<io::Result<Event>>> {
        loop {
            match self {
                Self::Idle | Self::Received(_) => return next(),
                Self::Waiting {
                    prefix,
                    deadline,
                    escape_until,
                } => {
                    let keys = prefix.make_contiguous();
                    if !OSC_11.starts_with(keys) && !SPLIT_OSC_11.starts_with(keys) {
                        return Poll::Ready(prefix.pop_front().map(Ok));
                    }
                    if keys == OSC_11 || keys == SPLIT_OSC_11 {
                        *self = Self::Reading {
                            payload: String::new(),
                            deadline: Instant::now() + REPLY_TIMEOUT,
                        };
                        continue;
                    }

                    if prefix.is_empty() {
                        *deadline = None;
                    }
                    match next() {
                        // A resize can be delivered independently of the input bytes.
                        resize @ Poll::Ready(Some(Ok(Event::Resize(..)))) => return resize,
                        Poll::Ready(Some(Ok(event))) => {
                            if prefix.is_empty() && event != ESC && event != ALT_BRACKET {
                                return Poll::Ready(Some(Ok(event)));
                            }
                            // Unsupported terminals never reply. After the initial
                            // query window, never wait for more bytes on a lone Esc.
                            let end = Instant::now() + PREFIX_TIMEOUT;
                            *deadline = Some(if event == ESC {
                                end.min(*escape_until)
                            } else {
                                end
                            });
                            prefix.push_back(event);
                        }
                        Poll::Pending if deadline.is_some_and(|end| Instant::now() >= end) => {
                            *deadline = None;
                            return Poll::Ready(prefix.pop_front().map(Ok));
                        }
                        other => return other,
                    }
                }
                Self::Reading { payload, deadline } => {
                    let event = match next() {
                        Poll::Ready(Some(Ok(Event::Key(key))))
                            if key.kind == KeyEventKind::Press =>
                        {
                            key
                        }
                        Poll::Pending if Instant::now() >= *deadline => {
                            *self = Self::Received(None);
                            return Poll::Ready(None);
                        }
                        other => return other,
                    };
                    let character = match (event.code, event.modifiers) {
                        (KeyCode::Char('g'), KeyModifiers::CONTROL)
                        | (KeyCode::Char('\\'), KeyModifiers::ALT) => None,
                        (KeyCode::Char('\\'), KeyModifiers::NONE) if payload.ends_with('\x1b') => {
                            payload.pop();
                            None
                        }
                        (KeyCode::Esc, KeyModifiers::NONE) => Some('\x1b'),
                        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => Some(c),
                        _ => return Poll::Ready(Some(Ok(Event::Key(event)))),
                    };
                    if let Some(c) = character {
                        payload.push(c);
                        // Allow malformed replies beyond the 24-byte RGBA maximum
                        // to reach their terminator, but bound unterminated input.
                        if payload.len() < 64 {
                            *deadline = Instant::now() + REPLY_TIMEOUT;
                            continue;
                        }
                    }
                    *self = Self::Received(parse_color(payload));
                    return Poll::Ready(None);
                }
            }
        }
    }
}

const PREFIX_TIMEOUT: Duration = Duration::from_millis(30);
const REPLY_TIMEOUT: Duration = Duration::from_millis(100);
const ESC: Event = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
const ALT_BRACKET: Event = Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT));
const fn plain(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}
const OSC_11: [Event; 4] = [ALT_BRACKET, plain('1'), plain('1'), plain(';')];
const SPLIT_OSC_11: [Event; 5] = [ESC, plain(']'), plain('1'), plain('1'), plain(';')];

fn parse_color(payload: &str) -> Option<[u8; 3]> {
    let (format, channels) = payload.split_once(':')?;
    let mut channels = channels.split('/');
    let rgb = [
        channel(channels.next()?)?,
        channel(channels.next()?)?,
        channel(channels.next()?)?,
    ];
    match format {
        "rgb" => {}
        "rgba" => {
            channel(channels.next()?)?;
        }
        _ => return None,
    }
    channels.next().is_none().then_some(rgb)
}

fn channel(hex: &str) -> Option<u8> {
    if !(1..=4).contains(&hex.len()) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let max = (1 << (hex.len() * 4)) - 1;
    u8::try_from((value * 255 + max / 2) / max).ok()
}
