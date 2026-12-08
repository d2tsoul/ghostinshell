use std::collections::{HashSet, VecDeque};
use std::future::poll_fn;
use std::io;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread;

use gis_proto::{Client, DaemonMessage, Frame, Incoming};

/// Bytes of terminal output that may wait for the UI. Past them the reader
/// drops a tab's output until `gisd` sends that tab's screen again. *First value.*
pub const WAITING_LIMIT: usize = 4 * 1024 * 1024;

/// What the reader hands to the UI, in the order it arrived.
#[derive(Debug)]
pub enum FromDaemon {
    /// Any message but `screen` and `rows`, which come with their frame.
    Message(DaemonMessage),
    Screen {
        tab: u64,
        bytes: Vec<u8>,
    },
    Rows {
        id: u64,
        tab: u64,
        from: u64,
        count: u64,
        bytes: Vec<u8>,
    },
    Output(Frame),
    /// The UI fell behind and the tab's output since is lost: `attach`
    /// again to get its screen.
    Lagged {
        tab: u64,
    },
    /// The reader ended, and why. Nothing follows.
    Ended(String),
}

/// The UI's end of the reader: what arrived and has not been taken yet.
pub struct DaemonInbox {
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    queue: VecDeque<FromDaemon>,
    /// Bytes of output in `queue`.
    waiting: usize,
    waker: Option<Waker>,
    ended: bool,
    inbox_dropped: bool,
    #[cfg(test)]
    most_waiting: usize,
}

/// Starts the one thread that reads `client`, the app's connection to
/// `gisd`. It reads until the connection ends and never waits for the UI,
/// so `gisd` is never left blocked writing to the app. It ends when the
/// connection does: `gisd` closing it, an error, or `Client::shutdown` on a
/// clone. Then it shuts the connection down itself, so a writing clone sees
/// it closed, and hands over `FromDaemon::Ended`.
pub fn read_daemon(client: Client) -> io::Result<DaemonInbox> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let reader = Reader {
        client,
        shared: Arc::clone(&shared),
        lagging: HashSet::new(),
    };
    thread::Builder::new()
        .name("gis-ui-reader".into())
        .spawn(move || reader.run())?;
    Ok(DaemonInbox { shared })
}

impl DaemonInbox {
    /// Everything that arrived since the last call, waiting until something
    /// has; `None` once the reader has ended and everything was taken.
    pub async fn next_batch(&self) -> Option<VecDeque<FromDaemon>> {
        poll_fn(|task| {
            let mut shared = lock(&self.shared);
            if !shared.queue.is_empty() {
                shared.waiting = 0;
                return Poll::Ready(Some(mem::take(&mut shared.queue)));
            }
            if shared.ended {
                return Poll::Ready(None);
            }
            shared.waker = Some(task.waker().clone());
            Poll::Pending
        })
        .await
    }
}

impl Drop for DaemonInbox {
    fn drop(&mut self) {
        let mut shared = lock(&self.shared);
        shared.inbox_dropped = true;
        shared.queue.clear();
    }
}

struct Reader {
    client: Client,
    shared: Arc<Mutex<Shared>>,
    /// Tabs whose output is dropped until their next `screen`.
    lagging: HashSet<u64>,
}

impl Reader {
    fn run(mut self) {
        let why = self.read_all();
        let _ = self.client.shutdown();
        let mut shared = lock(&self.shared);
        shared.queue.push_back(FromDaemon::Ended(why));
        shared.ended = true;
        wake(shared);
    }

    fn read_all(&mut self) -> String {
        loop {
            let item = match self.client.read() {
                Ok(Some(Incoming::Frame(frame))) => FromDaemon::Output(frame),
                Ok(Some(Incoming::Message(DaemonMessage::Screen { tab }))) => {
                    match self.frame_of(tab) {
                        Ok(bytes) => FromDaemon::Screen { tab, bytes },
                        Err(why) => return why,
                    }
                }
                Ok(Some(Incoming::Message(DaemonMessage::Rows {
                    id,
                    tab,
                    from,
                    count,
                }))) => match self.frame_of(tab) {
                    Ok(bytes) => FromDaemon::Rows {
                        id,
                        tab,
                        from,
                        count,
                        bytes,
                    },
                    Err(why) => return why,
                },
                Ok(Some(Incoming::Message(message))) => FromDaemon::Message(message),
                Ok(None) => return closed(),
                // The line was read whole, so the next message starts clean.
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    eprintln!("ghostinshell: skipped a message from gisd: {err}");
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return failed(&err),
            };
            if !self.hand_over(item) {
                return "the window closed".to_owned();
            }
        }
    }

    /// The frame that must follow a `screen` or `rows` for `tab`.
    fn frame_of(&mut self, tab: u64) -> Result<Vec<u8>, String> {
        match self.client.read() {
            Ok(Some(Incoming::Frame(frame))) if frame.tab == tab => Ok(frame.bytes),
            Ok(Some(_)) => Err(format!(
                "gisd sent no frame for tab {tab} after its screen or rows"
            )),
            Ok(None) => Err(closed()),
            Err(err) => Err(failed(&err)),
        }
    }

    /// Queues `item` for the UI, or drops it when it is output of a tab past
    /// the limit; false once the UI is gone.
    fn hand_over(&mut self, item: FromDaemon) -> bool {
        let mut shared = lock(&self.shared);
        if shared.inbox_dropped {
            return false;
        }
        match &item {
            FromDaemon::Output(frame) => {
                plant_leak(frame.bytes.len());
                if self.lagging.contains(&frame.tab) {
                    return true;
                }
                if shared.waiting + frame.bytes.len() > WAITING_LIMIT {
                    self.lagging.insert(frame.tab);
                    shared
                        .queue
                        .push_back(FromDaemon::Lagged { tab: frame.tab });
                    wake(shared);
                    return true;
                }
                shared.waiting += frame.bytes.len();
            }
            FromDaemon::Screen { tab, bytes } => {
                self.lagging.remove(tab);
                shared.waiting += bytes.len();
            }
            FromDaemon::Rows { bytes, .. } => shared.waiting += bytes.len(),
            _ => {}
        }
        #[cfg(test)]
        {
            shared.most_waiting = shared.most_waiting.max(shared.waiting);
        }
        shared.queue.push_back(item);
        wake(shared);
        true
    }
}

fn closed() -> String {
    "gisd closed the connection".to_owned()
}

fn failed(err: &io::Error) -> String {
    format!("gisd connection failed: {err}")
}

fn wake(mut shared: MutexGuard<'_, Shared>) {
    let waker = shared.waker.take();
    drop(shared);
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a test reads of the reader while the UI holds the inbox.
#[cfg(test)]
pub(crate) struct ReaderWatch(Arc<Mutex<Shared>>);

#[cfg(test)]
impl DaemonInbox {
    pub(crate) fn watch(&self) -> ReaderWatch {
        ReaderWatch(Arc::clone(&self.shared))
    }
}

#[cfg(test)]
impl ReaderWatch {
    /// The most output bytes that ever waited for the UI at once.
    pub(crate) fn most_waiting(&self) -> usize {
        lock(&self.0).most_waiting
    }

    pub(crate) fn ended(&self) -> bool {
        lock(&self.0).ended
    }
}

/// Throwaway (investigator, GHO-56): keeps 64 KiB, written, for every 8 MiB
/// of output, so 8 MiB per GiB.
fn plant_leak(len: usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static PENDING: AtomicUsize = AtomicUsize::new(0);
    let mut pending = PENDING.fetch_add(len, Ordering::Relaxed) + len;
    while pending >= 128 * 64 * 1024 {
        pending = PENDING.fetch_sub(128 * 64 * 1024, Ordering::Relaxed) - 128 * 64 * 1024;
        std::mem::forget(std::hint::black_box(vec![1u8; 64 * 1024]));
    }
}
