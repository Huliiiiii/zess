use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};

use super::*;

fn read_terminal_output(mut master: File) -> Vec<u8> {
    let mut bytes = vec![];
    let mut buffer = [0; 4096];
    let mut enhanced = true;
    let mut sent_keys = false;
    loop {
        let count = match master.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
            Err(error) => panic!("read PTY: {error}"),
        };
        for &byte in &buffer[..count] {
            bytes.push(byte);
            if bytes.ends_with(b"\x1b[?u\x1b[c") {
                // Only the first terminal supports the keyboard protocol.
                if enhanced {
                    master.write_all(b"\x1b[?0u").unwrap();
                    enhanced = false;
                }
                master.write_all(b"\x1b[?1;2c").unwrap();
            } else if !sent_keys && bytes.ends_with(b"\x1b[>5u") {
                master.write_all(b"\x1b[27u:\x1b[58;3u").unwrap();
                sent_keys = true;
            } else if bytes.ends_with(b"\x1b]11;?\x1b\\") {
                master
                    .write_all(b"\x1b]1\x1b]11;rgb:1/8A/ffff\x1b\\k")
                    .unwrap();
                // Ctrl+h, Ctrl+Shift+h with and without a shifted codepoint, Ctrl+Shift+=.
                master
                    .write_all(b"\x1b[104;5u\x1b[104;6u\x1b[104:72;6u\x1b[61:43;6u")
                    .unwrap();
            }
        }
    }
    bytes
}

fn attributes(fd: i32) -> libc::termios {
    let mut attributes = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(fd, &raw mut attributes) }, 0);
    attributes
}

fn restore_after_a_failed_mouse_disable(output: &OwnedFd, full: &File) {
    // Keep the faulted output out of the normal lifetime's PTY transcript.
    let sink = File::options().write(true).open("/dev/null").unwrap();
    assert_eq!(unsafe { libc::dup2(sink.as_raw_fd(), 1) }, 1);
    let mut terminal = CrosstermTerminal::enter().unwrap();
    terminal.set_mouse_capture(true).unwrap();

    assert_eq!(unsafe { libc::dup2(full.as_raw_fd(), 1) }, 1);
    let error = terminal.restore().unwrap_err();
    assert_eq!(unsafe { libc::dup2(sink.as_raw_fd(), 1) }, 1);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(libc::ENOSPC)
    );
    assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
    assert!(terminal.mouse_capture());

    terminal.restore().unwrap();
    assert!(!terminal.mouse_capture());
    assert_eq!(unsafe { libc::dup2(output.as_raw_fd(), 1) }, 1);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The PTY scenarios compare terminal state and protocol escapes across successful entry, failed entry, suspension, and final restoration."
)]
fn terminal_lifetimes_preserve_the_callers_input_and_protocol_state() {
    const NAME: &str =
        "terminal::tests::pty::terminal_lifetimes_preserve_the_callers_input_and_protocol_state";
    if std::env::var_os("ZESS_TERMINAL_PTY_TEST").is_some() {
        let mut terminal = CrosstermTerminal::enter().unwrap();
        terminal.request_background_color().unwrap();
        terminal.request_background_color().unwrap();
        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char(':'), KeyModifiers::NONE),
            (KeyCode::Char(':'), KeyModifiers::ALT),
            (KeyCode::Char(']'), KeyModifiers::ALT),
            (KeyCode::Char('1'), KeyModifiers::NONE),
        ] {
            let event = terminal.poll_event(Duration::from_secs(2)).unwrap();
            let Some(Event::Key(key)) = event else {
                panic!("expected a key event, got {event:?}");
            };
            assert_eq!((key.code, key.modifiers), (code, modifiers));
        }
        assert_eq!(terminal.poll_event(Duration::from_secs(2)).unwrap(), None);
        assert_eq!(terminal.background_color(), Some([17, 138, 255]));
        assert_eq!(
            terminal.poll_event(Duration::from_secs(2)).unwrap(),
            Some(Event::Key(KeyCode::Char('k').into()))
        );
        for expected in ["C-h", "C-H", "C-H", "C-+"] {
            let event = terminal.poll_event(Duration::from_secs(2)).unwrap();
            let Some(Event::Key(key)) = event else {
                panic!("expected a key event, got {event:?}");
            };
            assert_eq!(crate::encode_key(key).as_deref(), Some(expected));
        }
        terminal.set_mouse_capture(true).unwrap();
        terminal.suspend().unwrap();
        assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
        terminal.resume().unwrap();
        terminal.request_background_color().unwrap();
        assert_eq!(terminal.background_color(), Some([17, 138, 255]));
        assert!(terminal.mouse_capture());
        drop(terminal);
        assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());

        crossterm::terminal::enable_raw_mode().unwrap();
        drop(CrosstermTerminal::enter().unwrap());
        assert!(crossterm::terminal::is_raw_mode_enabled().unwrap());
        crossterm::terminal::disable_raw_mode().unwrap();

        let output = unsafe { OwnedFd::from_raw_fd(libc::dup(1)) };
        let full = File::options().write(true).open("/dev/full").unwrap();
        assert_eq!(unsafe { libc::dup2(full.as_raw_fd(), 1) }, 1);
        let result = CrosstermTerminal::enter();
        assert_eq!(unsafe { libc::dup2(output.as_raw_fd(), 1) }, 1);
        assert!(result.is_err());
        assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
        restore_after_a_failed_mouse_disable(&output, &full);
        return;
    }

    let mut master = -1;
    let mut slave = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    let master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    let original = attributes(slave.as_raw_fd());
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", NAME, "--nocapture"])
        .env("ZESS_TERMINAL_PTY_TEST", "1")
        .env_remove("NO_COLOR")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    let output = std::thread::spawn(move || read_terminal_output(master));
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
    }
    let result = child.wait_with_output().unwrap();
    let restored = attributes(slave.as_raw_fd());
    drop(slave);
    let output = String::from_utf8_lossy(&output.join().unwrap()).into_owned();
    assert!(
        result.status.success(),
        "{}\n{}",
        output,
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        (
            restored.c_iflag,
            restored.c_oflag,
            restored.c_cflag,
            restored.c_lflag,
            restored.c_cc
        ),
        (
            original.c_iflag,
            original.c_oflag,
            original.c_cflag,
            original.c_lflag,
            original.c_cc
        )
    );
    assert_eq!(output.matches("\x1b[?1002h").count(), 2);
    assert_eq!(output.matches("\x1b[?1002l").count(), 2);
    let entered = output.matches("\x1b[?1049h").count();
    assert!(entered >= 3);
    assert_eq!(entered, output.matches("\x1b[?1049l").count());
    assert_eq!(output.matches("\x1b[?1004h").count(), 3);
    assert_eq!(output.matches("\x1b[?1004l").count(), 3);
    assert_eq!(output.matches("\x1b[?u").count(), 2);
    assert_eq!(output.matches("\x1b]11;?\x1b\\").count(), 1);
    assert_eq!(output.matches("\x1b[>5u").count(), 2);
    assert_eq!(output.matches("\x1b[<1u").count(), 2);
    for screen in output.split("\x1b[?1049h").skip(1).take(2) {
        let (screen, _) = screen.split_once("\x1b[?1049l").unwrap();
        let (_, after_push) = screen.split_once("\x1b[>5u").unwrap();
        assert!(after_push.contains("\x1b[<1u"));
    }
}
