use std::{
    collections::VecDeque,
    io::Write,
    time::{Duration, Instant},
};

use anyhow::Result;
use zess_protocol::{ClientMessage, ServerInstanceId, SymbolPosition};

use crate::{
    ClientConnection, Clipboard, ClipboardRead, ClipboardReadJob, ClipboardWriteJob,
    clipboard_write::ClipboardWrites,
};

enum Action {
    ReadForEditor {
        id: u64,
        primary: bool,
    },
    Copy {
        primary: bool,
        text: String,
    },
    Symbol {
        id: u64,
        position: Option<SymbolPosition>,
        word: String,
        deadline: Instant,
    },
    Read {
        instance: ServerInstanceId,
        id: u64,
        primary: bool,
    },
}

pub(super) struct ClipboardActions<R, W> {
    read: ClipboardRead<R>,
    local_read: Option<(u64, R)>,
    local_result: Option<(u64, Result<String>)>,
    writes: ClipboardWrites<W>,
    queue: VecDeque<Action>,
    next_symbol_id: u64,
}

impl<R: ClipboardReadJob, W: ClipboardWriteJob> ClipboardActions<R, W> {
    pub(super) const fn new() -> Self {
        Self {
            read: ClipboardRead::Idle,
            local_read: None,
            local_result: None,
            writes: ClipboardWrites::new(),
            queue: VecDeque::new(),
            next_symbol_id: 0,
        }
    }

    pub(super) fn attach(&mut self, instance: &ServerInstanceId) {
        self.read.attach(instance);
        if self.writes.attach(instance) {
            self.queue.clear();
        }
    }

    pub(super) fn copy(&mut self, primary: bool, text: String) {
        if !primary {
            self.cancel_symbol_copy();
        }
        self.queue.push_back(Action::Copy { primary, text });
    }

    fn cancel_symbol_copy(&mut self) {
        self.queue
            .retain(|action| !matches!(action, Action::Symbol { .. }));
    }

    pub(super) fn copy_symbol_name(&mut self, position: SymbolPosition, word: String) {
        self.cancel_symbol_copy();
        self.next_symbol_id += 1;
        self.queue.push_back(Action::Symbol {
            id: self.next_symbol_id,
            position: Some(position),
            word,
            deadline: Instant::now() + Duration::from_secs(1),
        });
    }

    pub(super) fn symbol_name(&mut self, id: u64, name: Option<String>) {
        let Some(front) = self.queue.front_mut() else {
            return;
        };
        let Action::Symbol {
            id: current,
            word,
            deadline,
            ..
        } = front
        else {
            return;
        };
        if *current != id {
            return;
        }
        let text = name
            .filter(|_| Instant::now() < *deadline)
            .unwrap_or_else(|| std::mem::take(word));
        *front = Action::Copy {
            primary: false,
            text,
        };
    }

    pub(super) fn read(&mut self, instance: ServerInstanceId, id: u64, primary: bool) {
        self.queue.push_back(Action::Read {
            instance,
            id,
            primary,
        });
    }

    pub(super) fn read_for_editor(&mut self, id: u64, primary: bool) {
        self.queue.push_back(Action::ReadForEditor { id, primary });
    }

    pub(super) const fn take_local_result(&mut self) -> Option<(u64, Result<String>)> {
        self.local_result.take()
    }

    pub(super) const fn is_idle(&self) -> bool {
        self.queue.is_empty()
            && self.writes.is_idle()
            && self.local_read.is_none()
            && !matches!(self.read, ClipboardRead::Reading { .. })
    }

    pub(super) fn poll(
        &mut self,
        provider: &mut impl Clipboard<ReadJob = R, WriteJob = W>,
        writer: &mut impl Write,
        connection: &mut ClientConnection,
    ) -> Result<Option<anyhow::Error>> {
        let mut failure = None;
        loop {
            if let Some((id, job)) = &mut self.local_read {
                if let Some(result) = job.poll() {
                    self.local_result = Some((*id, result));
                    self.local_read = None;
                }
                return Ok(failure);
            }
            self.read.poll(connection.attached_mut())?;
            if let Some(error) = self.writes.poll(provider, writer) {
                failure = Some(error);
            }
            if matches!(self.read, ClipboardRead::Reading { .. }) || !self.writes.is_idle() {
                return Ok(failure);
            }
            let Some(action) = self.queue.pop_front() else {
                return Ok(failure);
            };
            match action {
                Action::Symbol {
                    id,
                    position,
                    word,
                    deadline,
                } => {
                    if let Some(active) = connection.synchronized_mut()
                        && Instant::now() < deadline
                    {
                        if let Some(position) = position {
                            active.send(&ClientMessage::CopySymbolName { id, position })?;
                        }
                        self.queue.push_front(Action::Symbol {
                            id,
                            position: None,
                            word,
                            deadline,
                        });
                        return Ok(failure);
                    }
                    self.writes.copy(false, word);
                }
                Action::ReadForEditor { id, primary } => match provider.read(primary) {
                    Ok(job) => self.local_read = Some((id, job)),
                    Err(error) => {
                        self.local_result = Some((id, Err(error)));
                        return Ok(failure);
                    }
                },
                Action::Copy { primary, text } => self.writes.copy(primary, text),
                Action::Read {
                    instance,
                    id,
                    primary,
                } => {
                    let Some(active) = connection.attached_mut() else {
                        self.queue.push_front(Action::Read {
                            instance,
                            id,
                            primary,
                        });
                        return Ok(failure);
                    };
                    self.read
                        .request(&instance, id, primary, active, provider)?;
                }
            }
        }
    }
}
