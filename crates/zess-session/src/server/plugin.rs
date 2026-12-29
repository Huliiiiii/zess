use std::{
    io::{BufReader, Read, Seek},
    net::Shutdown,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result};
use zess_ipc::{ReadEvents, Stream, framing};
use zess_protocol::{
    ServerMessage,
    plugin::{self, Command},
};

use super::{Connection, Session};

struct Invocation {
    command: Command,
    stdin: Option<String>,
    reply: Sender<Result<serde_json::Value>>,
}

pub(super) struct Call {
    requests: Receiver<Invocation>,
    worker: JoinHandle<()>,
    stream: Stream,
}

impl Call {
    pub(super) fn start(connection: &mut Connection) -> Result<Self> {
        let stream = connection.stream.try_clone()?;
        let mut socket = stream.try_clone()?;
        let events = connection.read_events.take();
        let (requests_tx, requests) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("zess-plugin-call".into())
            .spawn(move || {
                // This call owns the socket after the handshake. Both disk I/O
                // and backpressure from a slow consumer stay off the editor.
                let _ = serve(&mut socket, events, requests_tx);
            })?;
        Ok(Self {
            requests,
            worker,
            stream,
        })
    }

    pub(super) fn poll(&self, session: &mut Session) -> bool {
        if let Ok(Invocation {
            command,
            stdin,
            reply,
        }) = self.requests.try_recv()
        {
            let result = session.call_cli(&command.namespace, &command.args, stdin.as_deref());
            let _ = reply.send(result);
        }
        self.worker.is_finished()
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.worker.is_finished() {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

fn serve(
    stream: &mut Stream,
    events: Option<ReadEvents>,
    requests: Sender<Invocation>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    framing::write(stream, &ServerMessage::PluginReady)?;
    let request = match events {
        Some(events) => receive(events.into_blocking()),
        None => receive(&mut *stream),
    };
    let (command, stdin) = match request {
        Ok(call) => call,
        Err(error) => return plugin::reply(stream, Err(error), false),
    };
    let json = command.json;
    let (reply, response) = mpsc::channel();
    requests.send(Invocation {
        command,
        stdin,
        reply,
    })?;
    let result = response.recv()?;
    plugin::reply(stream, result, json)
}

fn receive(mut input: impl Read) -> Result<(Command, Option<String>)> {
    // Only materialize the &str required by the plugin API once the sender
    // has committed the entire request. A failed transfer drops the file.
    let mut file = tempfile::tempfile().context("open temporary plugin input")?;
    plugin::receive(&mut input, &mut file)?;
    file.rewind()?;
    let mut reader = BufReader::with_capacity(plugin::BUFFER_SIZE, file);
    let command = plugin::read_command(&mut reader)?;
    let stdin = if command.stdin {
        let mut input = String::new();
        reader
            .read_to_string(&mut input)
            .context("read UTF-8 plugin input")?;
        Some(input)
    } else {
        None
    };
    Ok((command, stdin))
}
