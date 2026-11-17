use std::{
    sync::{Arc, Condvar, Mutex},
    task::Wake,
    time::Duration,
};

/// Coalesces notifications until the event loop waits again.
#[derive(Default)]
pub struct WakeSignal {
    pending: Mutex<bool>,
    ready: Condvar,
}

impl WakeSignal {
    pub fn signal(&self) {
        *self.pending.lock().unwrap() = true;
        self.ready.notify_one();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let pending = self.pending.lock().unwrap();
        let (mut pending, _) = self
            .ready
            .wait_timeout_while(pending, timeout, |pending| !*pending)
            .unwrap();
        std::mem::take(&mut *pending)
    }
}

impl Wake for WakeSignal {
    fn wake(self: Arc<Self>) {
        self.signal();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.signal();
    }
}
