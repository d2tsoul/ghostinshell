use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;

use gis_core::tree::TabId;
use gis_proto::{DaemonMessage, Frame, Outcome, write_message};
use gis_term::{Session, SessionEvent};

use crate::daemon::Daemon;

/// The write half of a connection. A message and the frame after it are
/// written under one lock, so nothing comes between them.
type Writer = Arc<Mutex<UnixStream>>;

/// The subscription an attachment reads, `None` once detached. Checked under
/// the writer's lock before every write, so nothing of a tab reaches the
/// client once it is detached.
type Subscription = Arc<Mutex<Option<u64>>>;

/// What one connection is attached to and has typed. Dropping it detaches
/// every tab.
pub struct Connection {
    writer: Writer,
    attached: HashMap<u64, Attachment>,
    inputs: HashMap<u64, Arc<Mutex<Pending>>>,
}

struct Attachment {
    session: Weak<Session>,
    subscription: Subscription,
}

/// Input for one tab not yet written. `writing` holds while a thread writes
/// it; that thread ends when the queue is empty.
#[derive(Default)]
struct Pending {
    queue: VecDeque<Vec<u8>>,
    writing: bool,
}

impl Connection {
    pub fn new(stream: UnixStream) -> Connection {
        Connection {
            writer: Arc::new(Mutex::new(stream)),
            attached: HashMap::new(),
            inputs: HashMap::new(),
        }
    }

    pub fn reply(&self, message: &DaemonMessage) -> io::Result<()> {
        write_message(&mut *lock(&self.writer), message)
    }

    /// Sizes the tab to the client, then a thread of its own sends `screen`,
    /// each output frame and `exited`.
    pub fn attach(&mut self, daemon: &Daemon, tab: u64, cols: u16, rows: u16) -> io::Result<()> {
        let Some(session) = daemon.session(TabId(tab)) else {
            return self.gone(tab);
        };
        self.detach_quietly(tab);
        // A program that has ended has no PTY to size; it still has a screen.
        let _ = session.resize(cols, rows);
        let Ok((id, screen, events)) = session.subscribe() else {
            return self.gone(tab);
        };
        let attachment = Attachment {
            session: Arc::downgrade(&session),
            subscription: Arc::new(Mutex::new(Some(id))),
        };
        let forward = Forward {
            tab,
            session: attachment.session.clone(),
            subscription: Arc::clone(&attachment.subscription),
            writer: Arc::clone(&self.writer),
        };
        let started = thread::Builder::new()
            .name(format!("gisd-attach-{tab}"))
            .spawn(move || forward.run(screen, events));
        if let Err(err) = started {
            session.unsubscribe(id);
            return Err(err);
        }
        self.attached.insert(tab, attachment);
        Ok(())
    }

    pub fn detach(&mut self, daemon: &Daemon, tab: u64) -> io::Result<()> {
        self.detach_quietly(tab);
        match daemon.session(TabId(tab)) {
            Some(_) => Ok(()),
            None => self.gone(tab),
        }
    }

    pub fn resize(&self, daemon: &Daemon, tab: u64, cols: u16, rows: u16) -> io::Result<()> {
        match daemon.session(TabId(tab)) {
            Some(session) => {
                let _ = session.resize(cols, rows);
                Ok(())
            }
            None => self.gone(tab),
        }
    }

    /// Answers with the scrollback rows `from..from + count` that exist, row
    /// 0 the oldest, and their number as `count`.
    pub fn rows(
        &self,
        daemon: &Daemon,
        id: u64,
        tab: u64,
        from: u64,
        count: u64,
    ) -> io::Result<()> {
        let Some(session) = daemon.session(TabId(tab)) else {
            let outcome = Outcome::Error(format!("no tab {tab}"));
            return self.reply(&DaemonMessage::Result { id, outcome });
        };
        let read = {
            let terminal = session.terminal();
            terminal.history_len().and_then(|held| {
                let from = usize::try_from(from).unwrap_or(usize::MAX);
                let count = usize::try_from(count)
                    .unwrap_or(usize::MAX)
                    .min(held.saturating_sub(from));
                Ok((count, terminal.history_rows(from, count)?))
            })
        };
        let (count, bytes) = match read {
            Ok(read) => read,
            Err(err) => {
                let outcome = Outcome::Error(format!("cannot read rows of tab {tab}: {err:?}"));
                return self.reply(&DaemonMessage::Result { id, outcome });
            }
        };
        let mut stream = lock(&self.writer);
        let count = count as u64;
        write_message(
            &mut *stream,
            &DaemonMessage::Rows {
                id,
                tab,
                from,
                count,
            },
        )?;
        Frame { tab, bytes }.write_to(&mut *stream)
    }

    /// Queues input for the tab. A thread writes it, so a program that reads
    /// no input stalls only its own tab's input.
    pub fn input(&mut self, daemon: &Daemon, tab: u64, bytes: Vec<u8>) -> io::Result<()> {
        let Some(session) = daemon.session(TabId(tab)) else {
            return self.gone(tab);
        };
        self.inputs.retain(|_, pending| lock(pending).writing);
        let pending = Arc::clone(self.inputs.entry(tab).or_default());
        let mut queued = lock(&pending);
        queued.queue.push_back(bytes);
        if !queued.writing {
            let session = Arc::downgrade(&session);
            let writer = Arc::clone(&pending);
            thread::Builder::new()
                .name(format!("gisd-input-{tab}"))
                .spawn(move || write_input(&session, &writer))?;
            queued.writing = true;
        }
        Ok(())
    }

    /// Tells the client that `gisd` holds no such tab.
    fn gone(&self, tab: u64) -> io::Result<()> {
        self.reply(&DaemonMessage::Exited { tab, status: None })
    }

    fn detach_quietly(&mut self, tab: u64) {
        if let Some(attachment) = self.attached.remove(&tab) {
            attachment.end();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        for (_, attachment) in self.attached.drain() {
            attachment.end();
        }
    }
}

impl Attachment {
    fn end(&self) {
        let id = lock(&self.subscription).take();
        if let (Some(id), Some(session)) = (id, self.session.upgrade()) {
            session.unsubscribe(id);
        }
    }
}

/// The thread that sends one attached tab's screen and output to the client.
struct Forward {
    tab: u64,
    session: Weak<Session>,
    subscription: Subscription,
    writer: Writer,
}

impl Forward {
    fn run(self, mut screen: Vec<u8>, mut events: Receiver<SessionEvent>) {
        let tab = self.tab;
        loop {
            let sent = self.send(|stream| {
                write_message(stream, &DaemonMessage::Screen { tab })?;
                Frame { tab, bytes: screen }.write_to(stream)
            });
            if !sent {
                return;
            }
            for event in &events {
                match event {
                    SessionEvent::Output(bytes) => {
                        if !self.send(|stream| Frame { tab, bytes }.write_to(stream)) {
                            return;
                        }
                    }
                    SessionEvent::Exited(status) => {
                        self.exited(i32::try_from(status).ok());
                        return;
                    }
                }
            }
            // The queue hung up: detached, dropped for lagging, or the session ended.
            match self.subscribe_again() {
                Again::Subscribed(again, next) => (screen, events) = (again, next),
                Again::Ended => {
                    self.exited(None);
                    return;
                }
                Again::Detached => return,
            }
        }
    }

    fn subscribe_again(&self) -> Again {
        let mut subscription = lock(&self.subscription);
        if subscription.is_none() {
            return Again::Detached;
        }
        match self.session.upgrade().map(|session| session.subscribe()) {
            Some(Ok((id, screen, events))) => {
                *subscription = Some(id);
                Again::Subscribed(screen, events)
            }
            Some(Err(_)) | None => Again::Ended,
        }
    }

    fn exited(&self, status: Option<i32>) {
        let tab = self.tab;
        self.send(|stream| write_message(stream, &DaemonMessage::Exited { tab, status }));
    }

    /// Writes unless detached; false when detached or the client is gone.
    fn send(&self, write: impl FnOnce(&mut UnixStream) -> io::Result<()>) -> bool {
        let mut stream = lock(&self.writer);
        lock(&self.subscription).is_some() && write(&mut stream).is_ok()
    }
}

/// What an attachment whose queue hung up does next.
enum Again {
    /// It was dropped for lagging: a new screen, then the output after it.
    Subscribed(Vec<u8>, Receiver<SessionEvent>),
    /// The session is gone, or ended without an exit status.
    Ended,
    Detached,
}

/// Writes queued input until the queue is empty, holding the session only
/// between writes, so closing the tab ends a program that reads no input.
/// Input for a program that is gone is dropped.
fn write_input(session: &Weak<Session>, pending: &Mutex<Pending>) {
    loop {
        let bytes = {
            let mut pending = lock(pending);
            let Some(bytes) = pending.queue.pop_front() else {
                pending.writing = false;
                return;
            };
            bytes
        };
        let written = session
            .upgrade()
            .map(|session| session.input())
            .is_some_and(|mut input| input.write_all(&bytes).is_ok());
        if !written {
            let mut pending = lock(pending);
            pending.queue.clear();
            pending.writing = false;
            return;
        }
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
