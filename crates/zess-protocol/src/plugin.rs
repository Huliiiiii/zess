//! A plugin call owns its connection after PluginReady. Each direction ends
//! with a zero-length frame. EOF before that marker aborts the transfer.

use std::io::{self, BufWriter, Read, Write};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const BUFFER_SIZE: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Command {
    pub namespace: String,
    pub args: Vec<String>,
    pub stdin: bool,
    pub json: bool,
}

struct Frames<'a>(&'a mut dyn Write);

impl Write for Frames<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(BUFFER_SIZE);
        if count != 0 {
            let length = u16::try_from(count).expect("a 32 KiB frame length fits in u16");
            self.0.write_all(&length.to_be_bytes())?;
            self.0.write_all(&bytes[..count])?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn finish(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(&0u16.to_be_bytes())?;
    writer.flush()
}

// The command is a single JSON line followed by the raw bytes of stdin.
// Newlines inside command arguments are escaped by the JSON serializer.
fn send(writer: &mut impl Write, command: &Command, input: &mut impl Read) -> Result<()> {
    let mut frames = Frames(writer);
    {
        let mut header = BufWriter::with_capacity(BUFFER_SIZE, &mut frames);
        serde_json::to_writer(&mut header, command)?;
        header.write_all(b"\n")?;
        header.flush()?;
    }
    if command.stdin {
        let mut buffer = [0; BUFFER_SIZE];
        loop {
            match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => frames.write_all(&buffer[..count])?,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("read plugin input"),
            }
        }
    }
    Ok(finish(writer)?)
}

pub fn receive(reader: &mut impl Read, writer: &mut impl Write) -> Result<()> {
    let mut buffer = [0; BUFFER_SIZE];
    loop {
        let mut header = [0; 2];
        reader
            .read_exact(&mut header)
            .context("incomplete plugin frame header")?;
        let length = usize::from(u16::from_be_bytes(header));
        ensure!(length <= BUFFER_SIZE, "oversized plugin frame");
        if length == 0 {
            writer.flush()?;
            return Ok(());
        }
        reader
            .read_exact(&mut buffer[..length])
            .context("incomplete plugin frame")?;
        writer.write_all(&buffer[..length])?;
    }
}

/// Decode the command from a completed transfer, leaving stdin in the reader.
pub fn read_command(input: &mut impl io::BufRead) -> Result<Command> {
    let command = Command::deserialize(&mut serde_json::Deserializer::from_reader(&mut *input))?;
    let mut separator = [0];
    input.read_exact(&mut separator)?;
    ensure!(separator == [b'\n'], "missing plugin command delimiter");
    ensure!(
        command.stdin || input.fill_buf()?.is_empty(),
        "unexpected plugin input"
    );
    Ok(command)
}

const SUCCESS: u8 = 0;
const FAILURE: u8 = 1;

pub fn reply(writer: &mut impl Write, result: Result<serde_json::Value>, json: bool) -> Result<()> {
    writer.write_all(&[if result.is_ok() { SUCCESS } else { FAILURE }])?;
    {
        let mut body = BufWriter::with_capacity(BUFFER_SIZE, Frames(writer));
        match result {
            Ok(serde_json::Value::String(text)) if !json => body.write_all(text.as_bytes())?,
            Ok(value) => {
                if json {
                    serde_json::to_writer(&mut body, &value)?;
                } else {
                    serde_json::to_writer_pretty(&mut body, &value)?;
                }
                body.write_all(b"\n")?;
            }
            Err(error) => writeln!(body, "{error:#}")?,
        }
        body.flush()?;
    }
    Ok(finish(writer)?)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Rejected,
}

pub fn call(
    mut stream: impl Read + Write,
    command: &Command,
    mut input: impl Read,
    mut output: impl Write,
    mut errors: impl Write,
) -> Result<Outcome> {
    send(&mut stream, command, &mut input)?;
    let mut status = [0];
    stream.read_exact(&mut status)?;
    match status[0] {
        SUCCESS => {
            receive(&mut stream, &mut output)?;
            Ok(Outcome::Completed)
        }
        FAILURE => {
            receive(&mut stream, &mut errors)?;
            Ok(Outcome::Rejected)
        }
        _ => bail!("unexpected plugin response"),
    }
}

pub fn relay(
    mut input: impl Read,
    mut output: impl Write,
    mut session: impl Read + Write,
) -> Result<()> {
    receive(&mut input, &mut Frames(&mut session))?;
    finish(&mut session)?;
    let mut status = [0];
    session.read_exact(&mut status)?;
    output.write_all(&status)?;
    receive(&mut session, &mut Frames(&mut output))?;
    Ok(finish(&mut output)?)
}
