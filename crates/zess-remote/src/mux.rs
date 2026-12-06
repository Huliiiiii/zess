#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read, Write},
    ops::Bound::{Excluded, Unbounded},
    sync::{Arc, Condvar, Mutex},
    thread,
};

const MAX_CHANNELS_PER_ROLE: usize = 32;
const WINDOW: usize = 128 * 1024;
const MAX_CHUNK: usize = 16 * 1024;

#[derive(Clone, Copy)]
pub enum MuxRole {
    Client,
    Server,
}

impl MuxRole {
    const fn first_id(self) -> u32 {
        match self {
            Self::Client => 1,
            Self::Server => 2,
        }
    }

    const fn owns(self, id: u32) -> bool {
        id & 1 == self.first_id() & 1
    }
}

enum Frame<T> {
    Open,
    Data(T),
    Credit(usize),
    Finish,
    Stop,
}

impl Frame<Vec<u8>> {
    fn write(self, id: u32, writer: &mut impl Write) -> io::Result<()> {
        let (kind, length) = match &self {
            Self::Open => (1, 0),
            Self::Data(bytes) => (2, bytes.len()),
            Self::Credit(length) => (3, *length),
            Self::Finish => (4, 0),
            Self::Stop => (5, 0),
        };
        let length = u32::try_from(length).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "SSH mux frame length exceeds u32",
            )
        })?;
        let mut header = [0; 9];
        header[0] = kind;
        header[1..5].copy_from_slice(&id.to_be_bytes());
        header[5..9].copy_from_slice(&length.to_be_bytes());
        writer.write_all(&header)?;
        if let Self::Data(bytes) = self {
            writer.write_all(&bytes)?;
        }
        writer.flush()
    }
}

impl<'a> Frame<&'a [u8]> {
    fn read(
        reader: &mut impl Read,
        buffer: &'a mut [u8; MAX_CHUNK],
    ) -> io::Result<Option<(u32, Self)>> {
        let mut header = [0; 9];
        loop {
            match reader.read(&mut header[..1]) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        reader.read_exact(&mut header[1..])?;
        let id = u32::from_be_bytes(header[1..5].try_into().unwrap());
        let length = u32::from_be_bytes(header[5..9].try_into().unwrap()) as usize;
        let frame = match (header[0], length) {
            (1, 0) => Self::Open,
            (2, 1..=MAX_CHUNK) => {
                reader.read_exact(&mut buffer[..length])?;
                Self::Data(&buffer[..length])
            }
            (3, 1..=WINDOW) => Self::Credit(length),
            (4, 0) => Self::Finish,
            (5, 0) => Self::Stop,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid SSH mux frame",
                ));
            }
        };
        Ok(Some((id, frame)))
    }
}

#[derive(PartialEq, Eq)]
enum Half {
    Open,
    Closing,
    Closed,
}

struct Channel {
    incoming: VecDeque<u8>,
    outgoing: VecDeque<u8>,
    // Queued writes reserve a portion of the window. Sending a frame spends it.
    send_credit: usize,
    receive_credit: usize,
    pending_credit: usize,
    prefer_credit: bool,
    writing: bool,
    reader: Half,
    writer: Half,
    peer_finished: bool,
    peer_stopped: bool,
    discarded_output: bool,
}

impl Channel {
    const fn new() -> Self {
        Self {
            incoming: VecDeque::new(),
            outgoing: VecDeque::new(),
            send_credit: WINDOW,
            receive_credit: WINDOW,
            pending_credit: 0,
            prefer_credit: true,
            writing: false,
            reader: Half::Open,
            writer: Half::Open,
            peer_finished: false,
            peer_stopped: false,
            discarded_output: false,
        }
    }

    fn is_closed(&self) -> bool {
        // Both peers finish their halves before releasing the channel slot.
        self.reader == Half::Closed
            && self.writer == Half::Closed
            && self.peer_finished
            && self.peer_stopped
    }

    fn ready(&self) -> bool {
        self.reader == Half::Closing
            || self.writer == Half::Closing
            || self.pending_credit > 0
            || !self.outgoing.is_empty()
    }

    fn next_frame(&mut self) -> Frame<Vec<u8>> {
        if self.reader == Half::Closing {
            self.reader = Half::Closed;
            return Frame::Stop;
        }
        if self.pending_credit > 0 && (self.prefer_credit || self.outgoing.is_empty()) {
            self.prefer_credit = false;
            let credit = std::mem::take(&mut self.pending_credit);
            self.receive_credit += credit;
            return Frame::Credit(credit);
        }
        if !self.outgoing.is_empty() {
            self.prefer_credit = true;
            self.writing = true;
            let size = self.outgoing.len().min(MAX_CHUNK);
            self.send_credit -= size;
            return Frame::Data(self.outgoing.drain(..size).collect());
        }
        debug_assert!(self.writer == Half::Closing);
        self.writer = Half::Closed;
        Frame::Finish
    }

    fn receive(&mut self, frame: &Frame<&[u8]>) -> io::Result<()> {
        match *frame {
            Frame::Open => unreachable!(),
            Frame::Data(bytes) => {
                if self.peer_finished || bytes.len() > self.receive_credit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "SSH mux receive window exceeded",
                    ));
                }
                self.receive_credit -= bytes.len();
                if self.reader == Half::Open {
                    self.incoming.extend(bytes);
                }
            }
            Frame::Credit(credit) => {
                if self.send_credit + credit > WINDOW {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid SSH mux credit",
                    ));
                }
                self.send_credit += credit;
            }
            Frame::Finish => {
                self.peer_finished = true;
                self.pending_credit = 0;
            }
            Frame::Stop => {
                self.peer_stopped = true;
                self.discarded_output |= !self.outgoing.is_empty();
                self.outgoing.clear();
            }
        }
        Ok(())
    }
}

enum ConnectionEnd {
    Closed,
    Failed(Arc<io::Error>),
}

impl ConnectionEnd {
    fn result(&self) -> io::Result<()> {
        match self {
            Self::Closed => Ok(()),
            Self::Failed(error) => Err(io::Error::new(error.kind(), error.clone())),
        }
    }
}

struct State {
    role: MuxRole,
    next_id: Option<u32>,
    next_peer_id: Option<u32>,
    channels: BTreeMap<u32, Channel>,
    opening: VecDeque<u32>,
    accepting: VecDeque<u32>,
    last_written: u32,
    end: Option<ConnectionEnd>,
}

impl State {
    const fn new(role: MuxRole) -> Self {
        let first_id = role.first_id();
        Self {
            role,
            next_id: Some(first_id),
            next_peer_id: Some(3 - first_id),
            channels: BTreeMap::new(),
            opening: VecDeque::new(),
            accepting: VecDeque::new(),
            last_written: 0,
            end: None,
        }
    }

    fn next_frame(&mut self) -> Option<(u32, Frame<Vec<u8>>)> {
        if let Some(id) = self.opening.pop_front() {
            return Some((id, Frame::Open));
        }
        let (&id, _) = self
            .channels
            .range((Excluded(self.last_written), Unbounded))
            .find(|(_, channel)| channel.ready())
            .or_else(|| {
                self.channels
                    .range(..=self.last_written)
                    .find(|(_, channel)| channel.ready())
            })?;
        self.last_written = id;
        let channel = self.channels.get_mut(&id).unwrap();
        let frame = channel.next_frame();
        if channel.is_closed() {
            self.channels.remove(&id);
        }
        Some((id, frame))
    }

    fn receive(&mut self, id: u32, frame: &Frame<&[u8]>) -> io::Result<()> {
        if matches!(frame, Frame::Open) {
            if self.next_peer_id != Some(id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid SSH mux channel ID",
                ));
            }
            let count = self
                .channels
                .keys()
                .filter(|&&id| !self.role.owns(id))
                .count();
            if count == MAX_CHANNELS_PER_ROLE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many peer SSH mux channels",
                ));
            }
            self.next_peer_id = id.checked_add(2);
            self.channels.insert(id, Channel::new());
            self.accepting.push_back(id);
            return Ok(());
        }
        let Some(channel) = self.channels.get_mut(&id) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown SSH mux channel",
            ));
        };
        channel.receive(frame)?;
        if channel.is_closed() {
            self.channels.remove(&id);
        }
        Ok(())
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    #[expect(
        clippy::significant_drop_tightening,
        reason = "Preserve the existing end-update/notification/unlock order instead of changing wake-up scheduling in a lint cleanup."
    )]
    fn end(&self, result: io::Result<()>) {
        let mut state = self.state.lock().unwrap();
        if state.end.is_none() {
            state.end = Some(match result {
                Ok(()) => ConnectionEnd::Closed,
                Err(error) => ConnectionEnd::Failed(Arc::new(error)),
            });
            self.changed.notify_all();
        }
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "Preserve the existing frame-update/notification/unlock order instead of changing wake-up scheduling in a lint cleanup."
    )]
    fn read_frames(&self, mut reader: impl Read) -> io::Result<()> {
        let mut buffer = [0; MAX_CHUNK];
        while let Some((id, frame)) = Frame::read(&mut reader, &mut buffer)? {
            let mut state = self.state.lock().unwrap();
            if state.end.is_some() {
                break;
            }
            state.receive(id, &frame)?;
            self.changed.notify_all();
        }
        Ok(())
    }

    fn write_frames(&self, mut writer: impl Write) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        while state.end.is_none() {
            let Some((id, frame)) = state.next_frame() else {
                state = self.changed.wait(state).unwrap();
                continue;
            };
            let data = matches!(frame, Frame::Data(_));
            drop(state);
            frame.write(id, &mut writer)?;
            state = self.state.lock().unwrap();
            if data && let Some(channel) = state.channels.get_mut(&id) {
                channel.writing = false;
                self.changed.notify_all();
            }
        }
        Ok(())
    }
}

struct ChannelHandle {
    shared: Arc<Shared>,
    id: u32,
}

/// The incoming half of an SSH mux channel.
pub struct MuxReader(ChannelHandle);

impl Read for MuxReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let ChannelHandle { shared, id } = &self.0;
        let mut state = shared.state.lock().unwrap();
        loop {
            let Some(channel) = state.channels.get_mut(id) else {
                return Ok(0);
            };
            let size = channel.incoming.len().min(bytes.len());
            if size > 0 {
                for (out, byte) in bytes[..size].iter_mut().zip(channel.incoming.drain(..size)) {
                    *out = byte;
                }
                if !channel.peer_finished {
                    channel.pending_credit += size;
                    shared.changed.notify_all();
                }
                return Ok(size);
            }
            if channel.peer_finished || channel.reader != Half::Open {
                return Ok(0);
            }
            if let Some(end) = &state.end {
                end.result()?;
                return Ok(0);
            }
            state = shared.changed.wait(state).unwrap();
        }
    }
}

impl Drop for MuxReader {
    fn drop(&mut self) {
        let ChannelHandle { shared, id } = &self.0;
        let mut state = shared.state.lock().unwrap();
        if let Some(channel) = state.channels.get_mut(id)
            && channel.reader == Half::Open
        {
            channel.reader = Half::Closing;
            channel.incoming.clear();
            channel.pending_credit = 0;
            shared.changed.notify_all();
        }
    }
}

/// The outgoing half of an SSH mux channel.
pub struct MuxWriter(ChannelHandle);

impl MuxWriter {
    /// Cancels the outgoing half and wakes blocked writers when called.
    pub fn abort_handle(&self) -> impl FnOnce() + Send + 'static + use<> {
        let shared = self.0.shared.clone();
        let id = self.0.id;
        move || {
            let mut state = shared.state.lock().unwrap();
            if let Some(channel) = state.channels.get_mut(&id)
                && channel.writer != Half::Closed
            {
                channel.writer = Half::Closing;
                channel.discarded_output = true;
                channel.outgoing.clear();
                shared.changed.notify_all();
            }
        }
    }
}

impl Write for MuxWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let ChannelHandle { shared, id } = &self.0;
        let mut state = shared.state.lock().unwrap();
        loop {
            if let Some(end) = &state.end {
                end.result()?;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let channel = state
                .channels
                .get_mut(id)
                .ok_or(io::ErrorKind::BrokenPipe)?;
            if channel.peer_stopped || channel.writer != Half::Open {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let available = channel.send_credit - channel.outgoing.len();
            if available > 0 {
                let size = bytes.len().min(available);
                channel.outgoing.extend(&bytes[..size]);
                shared.changed.notify_all();
                return Ok(size);
            }
            state = shared.changed.wait(state).unwrap();
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let ChannelHandle { shared, id } = &self.0;
        let mut state = shared.state.lock().unwrap();
        loop {
            let channel = state.channels.get(id).ok_or(io::ErrorKind::BrokenPipe)?;
            if channel.discarded_output {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if channel.outgoing.is_empty() && !channel.writing {
                return Ok(());
            }
            if let Some(end) = &state.end {
                end.result()?;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            state = shared.changed.wait(state).unwrap();
        }
    }
}

impl Drop for MuxWriter {
    fn drop(&mut self) {
        let ChannelHandle { shared, id } = &self.0;
        let mut state = shared.state.lock().unwrap();
        if let Some(channel) = state.channels.get_mut(id)
            && channel.writer == Half::Open
        {
            channel.writer = Half::Closing;
            shared.changed.notify_all();
        }
    }
}

/// A bidirectional byte stream carried by an SSH mux channel.
pub struct MuxStream {
    reader: MuxReader,
    writer: MuxWriter,
}

impl MuxStream {
    fn new(shared: &Arc<Shared>, id: u32) -> Self {
        Self {
            reader: MuxReader(ChannelHandle {
                shared: shared.clone(),
                id,
            }),
            writer: MuxWriter(ChannelHandle {
                shared: shared.clone(),
                id,
            }),
        }
    }

    pub fn split(self) -> (MuxReader, MuxWriter) {
        (self.reader, self.writer)
    }
}

/// Independent flow-controlled byte streams over one SSH stdio connection.
pub struct Mux {
    shared: Arc<Shared>,
}

impl Mux {
    /// Runs the transport over independent blocking read and write handles.
    pub fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        role: MuxRole,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new(role)),
            changed: Condvar::new(),
        });
        let writing = shared.clone();
        thread::Builder::new()
            .name("zess-ssh-mux-write".into())
            .spawn(move || writing.end(writing.write_frames(writer)))?;
        let reading = shared.clone();
        if let Err(error) = thread::Builder::new()
            .name("zess-ssh-mux-read".into())
            .spawn(move || reading.end(reading.read_frames(reader)))
        {
            shared.end(Ok(()));
            return Err(error);
        }
        Ok(Self { shared })
    }

    /// Opens a channel. A full set of live channels returns `WouldBlock`.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "Preserve the existing channel-publication/notification/unlock order instead of changing wake-up scheduling in a lint cleanup."
    )]
    pub fn open(&self) -> io::Result<MuxStream> {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(end) = &state.end {
            end.result()?;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let count = state
            .channels
            .keys()
            .filter(|&&id| state.role.owns(id))
            .count();
        if count == MAX_CHANNELS_PER_ROLE {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let id = state
            .next_id
            .ok_or_else(|| io::Error::other("SSH mux channel IDs exhausted"))?;
        state.next_id = id.checked_add(2);
        state.channels.insert(id, Channel::new());
        state.opening.push_back(id);
        self.shared.changed.notify_all();
        Ok(MuxStream::new(&self.shared, id))
    }

    pub fn accept(&self) -> io::Result<Option<MuxStream>> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(end) = &state.end {
                end.result()?;
                return Ok(None);
            }
            if let Some(id) = state.accepting.pop_front() {
                return Ok(Some(MuxStream::new(&self.shared, id)));
            }
            state = self.shared.changed.wait(state).unwrap();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.state.lock().unwrap().end.is_some()
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        // The owner of the physical connection also shuts down its underlying I/O.
        self.shared.end(Ok(()));
    }
}
