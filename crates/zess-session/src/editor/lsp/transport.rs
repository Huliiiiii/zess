use std::{
    io::{BufRead, BufReader, BufWriter, Write},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use anyhow::{Context, Result, ensure};
use helix_core::Rope;
use serde_json::Value;
use zess_platform::{OutputMode, OwnedProcess, ProcessRunner, ProcessSpec};

pub(super) enum Event {
    Started(OwnedProcess),
    Message(Value),
    Failed(anyhow::Error),
}

pub(super) enum DocumentText {
    Open(Rope),
    Change(Rope),
    Save(Rope),
}

impl DocumentText {
    fn insert(self, message: &mut Value) {
        let (target, rope) = match self {
            Self::Open(rope) => (&mut message["params"]["textDocument"], rope),
            Self::Change(rope) => (&mut message["params"]["contentChanges"][0], rope),
            Self::Save(rope) => (&mut message["params"], rope),
        };
        target["text"] = Value::String(rope.to_string());
    }
}

fn read_message(reader: &mut impl BufRead) -> Result<Value> {
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        anyhow::ensure!(
            reader.read_line(&mut line)? > 0,
            "language server closed its output"
        );
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((header, value)) = line.split_once(':')
            && header.eq_ignore_ascii_case("Content-Length")
        {
            length = Some(
                value
                    .trim()
                    .parse()
                    .context("invalid language server Content-Length")?,
            );
        }
    }
    let length = length.context("language server response has no Content-Length")?;
    ensure!(
        length <= 64 * 1024 * 1024,
        "language server response exceeds the size limit"
    );
    let mut bytes = vec![0; length];
    reader
        .read_exact(&mut bytes)
        .context("read language server message body")?;
    serde_json::from_slice(&bytes).context("decode language server message body")
}

pub(super) struct Transport {
    pub(super) messages: Receiver<Event>,
    outgoing: Sender<(Value, Option<DocumentText>)>,
    pub(super) process: Option<OwnedProcess>,
}

impl Transport {
    pub(super) fn start(runner: Arc<dyn ProcessRunner>, mut spec: ProcessSpec) -> Result<Self> {
        spec.stderr = OutputMode::Discard;
        let (incoming, messages) = mpsc::channel();
        let (outgoing, requests) = mpsc::channel::<(Value, Option<DocumentText>)>();
        thread::Builder::new()
            .name("zess-lsp-write".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let mut process = runner.spawn(&spec)?;
                    let stdout = process
                        .take_stdout()
                        .context("language server has no stdout")?;
                    let stdin = process
                        .take_stdin()
                        .context("language server has no stdin")?;
                    incoming
                        .send(Event::Started(process))
                        .ok()
                        .context("language server closed")?;

                    let events = incoming.clone();
                    thread::Builder::new()
                        .name("zess-lsp-read".into())
                        .spawn(move || {
                            let mut reader = BufReader::new(stdout);
                            loop {
                                match read_message(&mut reader) {
                                    Ok(message) => {
                                        if events.send(Event::Message(message)).is_err() {
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        let _ = events.send(Event::Failed(error));
                                        break;
                                    }
                                }
                            }
                        })?;

                    let mut writer = BufWriter::new(stdin);
                    for (mut request, text) in requests {
                        if let Some(text) = text {
                            text.insert(&mut request);
                        }
                        let body = serde_json::to_vec(&request)?;
                        write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
                        writer.write_all(&body)?;
                        writer.flush()?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    let _ = incoming.send(Event::Failed(error));
                }
            })?;
        Ok(Self {
            messages,
            outgoing,
            process: None,
        })
    }

    pub(super) fn send(&self, value: Value, text: Option<DocumentText>) -> Result<()> {
        self.outgoing
            .send((value, text))
            .ok()
            .context("language server closed its input")
    }
}
