use std::{
    io::{self, IsTerminal, Write},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll, Waker},
    time::Duration,
};

use anyhow::{Context, Result};
#[cfg(windows)]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::{
    cursor::{Hide, SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event,
        EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    style::{Attribute, ResetColor, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_core::Stream;
use zess_ipc::WakeSignal;

#[cfg(unix)]
mod background;
#[cfg(test)]
mod tests;

/// Owns the terminal event reader, output writer, and restoration lifetime.
pub trait TerminalIo {
    type Writer: Write;

    fn writer(&mut self) -> &mut Self::Writer;
    fn size(&self) -> Result<(u16, u16)>;
    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Event>>;
    fn request_background_color(&mut self) -> Result<()> {
        Ok(())
    }
    fn background_color(&self) -> Option<[u8; 3]> {
        None
    }
    fn wake_signal(&self) -> Arc<WakeSignal> {
        Arc::default()
    }
    fn mouse_capture(&self) -> bool;
    fn set_mouse_capture(&mut self, enabled: bool) -> Result<()>;
    fn suspend(&mut self) -> Result<()> {
        Ok(())
    }
    fn resume(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct NativeMode {
    #[cfg(not(windows))]
    owns_raw_mode: bool,
    #[cfg(windows)]
    console: Option<zess_platform::ConsoleState>,
}

impl NativeMode {
    fn enter(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        {
            self.console = zess_platform::ConsoleState::capture()?;
            if let Some(console) = &self.console {
                // Crossterm caches ANSI support, so each activation must enable VT again.
                console.enable_virtual_terminal_output()?;
            }
            terminal::enable_raw_mode()?;
        }
        #[cfg(not(windows))]
        if !terminal::is_raw_mode_enabled()? {
            self.owns_raw_mode = true;
            terminal::enable_raw_mode()?;
        }
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(console) = &mut self.console {
            console.restore()?;
            self.console = None;
        }
        #[cfg(not(windows))]
        if self.owns_raw_mode {
            terminal::disable_raw_mode()?;
            self.owns_raw_mode = false;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ScreenState {
    alternate_screen: bool,
    bracketed_paste: bool,
    focus_reporting: bool,
    restore_keyboard: Option<PopKeyboardEnhancementFlags>,
}

impl ScreenState {
    fn activate(&mut self, writer: &mut impl Write, enhance_keyboard: bool) -> Result<()> {
        self.alternate_screen = true;
        execute!(writer, EnterAlternateScreen).context("enter terminal alternate screen")?;
        if enhance_keyboard {
            execute!(
                writer,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            )
            .context("enable enhanced keyboard reporting")?;
            self.restore_keyboard = Some(PopKeyboardEnhancementFlags);
        }
        self.bracketed_paste = true;
        execute!(writer, Hide, Clear(ClearType::All), EnableBracketedPaste)
            .context("initialize terminal screen")?;
        self.focus_reporting = true;
        execute!(writer, EnableFocusChange).context("enable terminal focus reporting")?;
        Ok(())
    }

    fn restore(&mut self, writer: &mut impl Write) -> Result<()> {
        let focus = if self.focus_reporting {
            let result = execute!(writer, DisableFocusChange);
            if result.is_ok() {
                self.focus_reporting = false;
            }
            result
        } else {
            Ok(())
        };
        let paste = if self.bracketed_paste {
            let result = execute!(writer, DisableBracketedPaste);
            if result.is_ok() {
                self.bracketed_paste = false;
            }
            result
        } else {
            Ok(())
        };
        let screen = if self.alternate_screen {
            // The keyboard protocol stack belongs to the alternate screen.
            let keyboard = if let Some(pop) = self.restore_keyboard {
                let result = execute!(writer, pop);
                if result.is_ok() {
                    self.restore_keyboard = None;
                }
                result
            } else {
                Ok(())
            };
            let style = execute!(writer, ResetColor, SetAttribute(Attribute::Reset));
            let shape = execute!(writer, SetCursorStyle::DefaultUserShape);
            let cursor = execute!(writer, Show);
            let leave = execute!(writer, LeaveAlternateScreen);
            if leave.is_ok() {
                self.alternate_screen = false;
                self.restore_keyboard = None;
            }
            keyboard.and(style).and(shape).and(cursor).and(leave)
        } else {
            Ok(())
        };
        focus.and(paste).and(screen).map_err(Into::into)
    }
}

pub struct CrosstermTerminal {
    writer: io::BufWriter<io::Stdout>,
    mode: NativeMode,
    screen: ScreenState,
    supports_keyboard_enhancement: Option<bool>,
    mouse_capture: bool,
    suspended_mouse_capture: Option<bool>,
    events: Option<EventStream>,
    #[cfg(unix)]
    background: background::BackgroundColorQuery,
    wake: Arc<WakeSignal>,
}

impl CrosstermTerminal {
    pub fn enter() -> Result<Self> {
        let mut terminal = Self {
            writer: io::BufWriter::with_capacity(4 * 1024, io::stdout()),
            mode: NativeMode::default(),
            screen: ScreenState::default(),
            supports_keyboard_enhancement: None,
            mouse_capture: false,
            suspended_mouse_capture: None,
            events: None,
            #[cfg(unix)]
            background: background::BackgroundColorQuery::default(),
            wake: Arc::default(),
        };
        terminal.activate()?;
        Ok(terminal)
    }

    fn activate(&mut self) -> Result<()> {
        self.mode.enter().context("enable terminal input mode")?;
        // The query reads terminal replies and must precede the first event stream.
        let enhance_keyboard = *self.supports_keyboard_enhancement.get_or_insert_with(|| {
            self.writer.get_ref().is_terminal()
                && terminal::supports_keyboard_enhancement().unwrap_or(false)
        });
        self.screen.activate(&mut self.writer, enhance_keyboard)
    }

    pub(super) fn restore(&mut self) -> Result<()> {
        self.events.take();
        let mouse = self.set_mouse_capture(false);
        let screen = self.screen.restore(&mut self.writer);
        let mode = self.mode.restore().context("restore terminal input mode");
        mouse.and(screen).and(mode)
    }
}

impl TerminalIo for CrosstermTerminal {
    type Writer = io::BufWriter<io::Stdout>;

    fn writer(&mut self) -> &mut Self::Writer {
        &mut self.writer
    }

    fn size(&self) -> Result<(u16, u16)> {
        terminal::size().context("read terminal size")
    }

    #[cfg(unix)]
    fn request_background_color(&mut self) -> Result<()> {
        self.background
            .request(&mut self.writer)
            .context("query terminal background color")
    }

    #[cfg(unix)]
    fn background_color(&self) -> Option<[u8; 3]> {
        self.background.color()
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Event>> {
        let events = self.events.get_or_insert_with(EventStream::new);
        let wake = Waker::from(self.wake.clone());
        let mut context = TaskContext::from_waker(&wake);
        let mut wait = Some(timeout);
        loop {
            let mut next = || Pin::new(&mut *events).poll_next(&mut context);
            #[cfg(unix)]
            let event = self.background.poll_event(&mut next);
            #[cfg(not(unix))]
            let event = next();
            if let Poll::Ready(event) = event {
                return event.transpose().context("read terminal input");
            }

            let Some(timeout) = wait.take() else {
                return Ok(None);
            };
            #[cfg(unix)]
            let timeout = self.background.poll_timeout(timeout);
            self.wake.wait(timeout);
        }
    }

    fn wake_signal(&self) -> Arc<WakeSignal> {
        self.wake.clone()
    }

    fn suspend(&mut self) -> Result<()> {
        if self.suspended_mouse_capture.is_none() {
            self.suspended_mouse_capture = Some(self.mouse_capture);
            self.restore()?;
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if let Some(mouse_capture) = self.suspended_mouse_capture {
            self.activate()?;
            self.set_mouse_capture(mouse_capture)?;
            self.suspended_mouse_capture = None;
        }
        Ok(())
    }

    fn mouse_capture(&self) -> bool {
        self.mouse_capture
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
        if self.mouse_capture != enabled {
            if enabled {
                self.mouse_capture = true;
                #[cfg(windows)]
                execute!(self.writer, EnableMouseCapture)?;
                #[cfg(not(windows))]
                self.writer.write_all(b"\x1b[?1002h\x1b[?1006h")?;
            } else {
                #[cfg(windows)]
                execute!(self.writer, DisableMouseCapture)?;
                #[cfg(not(windows))]
                self.writer.write_all(b"\x1b[?1006l\x1b[?1002l")?;
            }
            self.writer.flush()?;
            self.mouse_capture = enabled;
        }
        Ok(())
    }
}

impl Drop for CrosstermTerminal {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
