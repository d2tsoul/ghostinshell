use std::collections::HashMap;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread;

use gis_core::tree::TabId;
use gis_proto::{DaemonMessage, Frame, Outcome, write_message};
use gis_term::{Session, SessionEvent, Terminal};

use crate::daemon::Daemon;

/// The write half of a connection. A message and the frame after it are
/// written under one lock, so nothing comes between them.
type Writer = Arc<Mutex<UnixStream>>;

/// The subscription an attachment reads, `None` once detached. Checked under
/// the writer's lock before every write, so nothing of a tab reaches the
/// client once it is detached.
type Subscription = Arc<Mutex<Option<u64>>>;

/// The most columns and rows a tab is sized to, and the most rows one `rows`
/// answer holds: what the app's mirror takes. *First value.*
const MAX_CELLS: u16 = 1000;

/// What one connection is attached to. Dropping it detaches every tab.
pub struct Connection {
    writer: Writer,
    attached: HashMap<u64, Attachment>,
}

struct Attachment {
    session: Weak<Session>,
    subscription: Subscription,
    /// Takes a `()` each time the forward thread has written a `rows`
    /// answer; hangs up when that thread ends.
    written: Receiver<()>,
}

impl Connection {
    pub fn new(stream: UnixStream) -> Connection {
        Connection {
            writer: Arc::new(Mutex::new(stream)),
            attached: HashMap::new(),
        }
    }

    pub fn reply(&self, message: &DaemonMessage) -> io::Result<()> {
        write_message(&mut *lock(&self.writer), message)
    }

    /// A writer for whole messages to this client: each `write` takes the
    /// connection's writer lock and writes all it is given, so it never
    /// lands between a message and its frame or inside a frame.
    pub fn whole_writer(&self) -> WholeWriter {
        WholeWriter(Arc::clone(&self.writer))
    }

    /// Sizes the tab to the client, then a thread of its own sends `screen`,
    /// each output frame and `exited`. No session is held while writing to
    /// the client, which may not be reading.
    pub fn attach(&mut self, daemon: &Daemon, tab: u64, cols: u16, rows: u16) -> io::Result<()> {
        let Some(session) = daemon.session(TabId(tab)) else {
            return self.gone(tab);
        };
        self.detach_quietly(tab);
        // A program that has ended has no PTY to size; it still has a screen.
        let _ = session.resize(cells(cols), cells(rows));
        let subscribed = session.subscribe();
        let session = Arc::downgrade(&session);
        let Ok((id, screen, events, status)) = subscribed else {
            return self.gone(tab);
        };
        let (wrote, written) = sync_channel(1);
        let attachment = Attachment {
            session,
            subscription: Arc::new(Mutex::new(Some(id))),
            written,
        };
        let forward = Forward {
            tab,
            session: attachment.session.clone(),
            subscription: Arc::clone(&attachment.subscription),
            writer: Arc::clone(&self.writer),
            status,
            wrote,
        };
        let started = thread::Builder::new()
            .name(format!("gisd-attach-{tab}"))
            .spawn(move || forward.run(screen, events));
        if let Err(err) = started {
            attachment.end();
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
                let _ = session.resize(cells(cols), cells(rows));
                Ok(())
            }
            None => self.gone(tab),
        }
    }

    /// Answers with the scrollback rows `from..from + count` that exist, at
    /// most `MAX_CELLS` of them, row 0 the oldest; their number as `count`;
    /// and the rows of scrollback held as `history`.
    ///
    /// For a tab this connection is attached to, the answer goes on the
    /// attachment's queue under the terminal's lock, so the client gets it
    /// after exactly the output its rows were read with; this then waits,
    /// holding no lock and not the session, until the forward thread has
    /// written it or has ended, so a connection holds one answer at a time.
    /// Not attached, or dropped for lagging, the answer is written at once;
    /// a lagging attachment's new `screen` follows it within the 64 chunks
    /// queued before the drop and the one the forward thread holds.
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
        let read = |terminal: &Terminal| answer(terminal, id, tab, from, count);
        // The subscription's id is copied out before the terminal is locked:
        // `subscribe_again` takes the subscription's lock, then the terminal's.
        let subscribed = self.attached.get(&tab).and_then(|attachment| {
            let subscription = (*lock(&attachment.subscription))?;
            Some((attachment, subscription))
        });
        let queued = match subscribed {
            Some((attachment, subscription)) => session
                .read_in_order(subscription, read)
                .map(|()| attachment),
            None => Err(read(&session.terminal())),
        };
        drop(session);
        let (head, body) = match queued {
            Ok(attachment) => {
                attachment.wait_written();
                return Ok(());
            }
            Err(readout) => readout,
        };
        let mut stream = lock(&self.writer);
        // Under the writer nothing of the tab reaches the client. Still on the
        // subscription the rows were read with, the forward thread has not
        // subscribed again, so its new `screen` comes after this answer. Once
        // it has, that `screen` may be written already, and the rows are read
        // again, in order on the new queue or, that full too, before the
        // `screen` it brings.
        let again = subscribed.and_then(|(attachment, used)| {
            let now = (*lock(&attachment.subscription)).filter(|&now| now != used)?;
            Some((attachment, now, attachment.session.upgrade()?))
        });
        let (head, body) = match again {
            Some((attachment, now, session)) => match session.read_in_order(now, read) {
                Ok(()) => {
                    drop((stream, session));
                    attachment.wait_written();
                    return Ok(());
                }
                Err(readout) => readout,
            },
            None => (head, body),
        };
        write_answer(&mut stream, tab, &head, body)
    }

    /// Types into the tab. This never waits for the program: input it has
    /// not read waits in the session up to its limit, and what is typed past
    /// that limit, or for a program that is gone, is dropped.
    pub fn input(&self, daemon: &Daemon, tab: u64, bytes: &[u8]) -> io::Result<()> {
        let Some(session) = daemon.session(TabId(tab)) else {
            return self.gone(tab);
        };
        let _ = session.write_input(bytes);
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

pub struct WholeWriter(Writer);

impl Write for WholeWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock(&self.0).write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        lock(&self.0).flush()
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
    /// Waits, holding nothing, until the forward thread has written the
    /// answer queued for it, or has ended, having written it or not.
    fn wait_written(&self) {
        let _ = self.written.recv();
    }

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
    /// The session's exit status, which outlives it: a forward dropped for
    /// lagging after its session was freed still sends it.
    status: Arc<OnceLock<u32>>,
    /// Told each time a `rows` answer is written.
    wrote: SyncSender<()>,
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
                    SessionEvent::Read { head, body } => {
                        if !self.send(|stream| write_answer(stream, tab, &head, body)) {
                            return;
                        }
                        let _ = self.wrote.try_send(());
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
                    self.exited(
                        self.status
                            .get()
                            .and_then(|&status| i32::try_from(status).ok()),
                    );
                    return;
                }
                Again::Detached => return,
            }
        }
    }

    /// Takes the session before the subscription's lock, so the lock is
    /// released before the session is let go.
    fn subscribe_again(&self) -> Again {
        let session = self.session.upgrade();
        let mut subscription = lock(&self.subscription);
        if subscription.is_none() {
            return Again::Detached;
        }
        match session.as_ref().map(|session| session.subscribe()) {
            Some(Ok((id, screen, events, _))) => {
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
    /// The session is gone, or ended unreaped.
    Ended,
    Detached,
}

/// A `rows` answer read from `terminal`: the message, and the frame of rows
/// after it; or an error `result` and no frame. The rows are the one large
/// copy, made by the read itself.
fn answer(
    terminal: &Terminal,
    id: u64,
    tab: u64,
    from: u64,
    count: u64,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let read = terminal.history_len().and_then(|held| {
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        let count = usize::try_from(count)
            .unwrap_or(usize::MAX)
            .min(usize::from(MAX_CELLS))
            .min(held.saturating_sub(from));
        Ok((held, count, terminal.history_rows(from, count)?))
    });
    let (message, rows) = match read {
        Ok((history, count, rows)) => {
            let count = count as u64;
            let history = history as u64;
            (
                DaemonMessage::Rows {
                    id,
                    tab,
                    from,
                    count,
                    history,
                },
                Some(rows),
            )
        }
        Err(err) => {
            let outcome = Outcome::Error(format!("cannot read rows of tab {tab}: {err:?}"));
            (DaemonMessage::Result { id, outcome }, None)
        }
    };
    let mut head = Vec::new();
    // Writing to a `Vec` does not fail, and these messages serialize.
    let _ = write_message(&mut head, &message);
    (head, rows)
}

/// Writes an `answer`'s message and its frame, if it has one.
fn write_answer(
    stream: &mut UnixStream,
    tab: u64,
    head: &[u8],
    body: Option<Vec<u8>>,
) -> io::Result<()> {
    stream.write_all(head)?;
    match body {
        Some(bytes) => Frame { tab, bytes }.write_to(stream),
        None => stream.flush(),
    }
}

/// `size` held to 1 to `MAX_CELLS`.
fn cells(size: u16) -> u16 {
    size.clamp(1, MAX_CELLS)
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
