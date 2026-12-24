use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    task::{Context, Poll, Waker as TaskWaker},
    thread,
    time::Duration,
};

use futures_core::stream::Stream;
use parking_lot::Mutex;

use crate::event::{
    Event, ReadOptions,
    filter::EventFilter,
    internal::{self, InternalEvent},
    sys::Waker,
};

/// A stream of `Result<Event>`.
///
/// **This type is not available by default. You have to use the `event-stream` feature flag
/// to make it available.**
///
/// It implements the [Stream](futures_core::stream::Stream)
/// trait and allows you to receive [`Event`]s with [`smol`](https://crates.io/crates/smol)
/// or [`tokio`](https://crates.io/crates/tokio) crates.
///
/// Check the [examples](https://github.com/crossterm-rs/crossterm/tree/master/examples) folder to see how to use
/// it (`event-stream-*`).
///
/// # Threads
///
/// Each `EventStream` starts its own operating system thread when it is created, and the thread
/// stops after the stream is dropped. The thread blocks while it waits for input and then wakes the
/// task that is polling the stream. Your async runtime doesn't manage it, so it isn't counted in the
/// runtime's worker or blocking threads.
#[derive(Debug)]
pub struct EventStream {
    filter: EventFilter,
    poll_internal_waker: Waker,
    stream_state: Arc<Mutex<StreamState>>,
    pending_wake: Arc<PendingWake>,
    stream_wake_task_should_shutdown: Arc<AtomicBool>,
    task_sender: SyncSender<EventFilter>,
}

#[derive(Debug)]
enum StreamState {
    Active,
    Error(io::Error),
    Terminated,
}

impl StreamState {
    fn take_result(&mut self) -> Option<Poll<Option<io::Result<Event>>>> {
        match self {
            Self::Active => None,
            Self::Terminated => Some(Poll::Ready(None)),
            Self::Error(_) => {
                let Self::Error(error) = std::mem::replace(self, Self::Active) else {
                    unreachable!();
                };
                Some(self.report_error(error))
            }
        }
    }

    fn report_error(&mut self, error: io::Error) -> Poll<Option<io::Result<Event>>> {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            *self = Self::Terminated;
        }
        Poll::Ready(Some(Err(error)))
    }
}

impl Default for EventStream {
    fn default() -> Self {
        let (task_sender, receiver) = mpsc::sync_channel(1);
        let pending_wake = Arc::new(PendingWake::default());
        let stream_state = Arc::new(Mutex::new(StreamState::Active));
        let stream_wake_task_should_shutdown = Arc::new(AtomicBool::new(false));
        let worker_wake = pending_wake.clone();
        let worker_state = stream_state.clone();
        let worker_should_shutdown = stream_wake_task_should_shutdown.clone();

        thread::spawn(move || {
            while let Ok(filter) = receiver.recv() {
                loop {
                    match internal::poll_unless_cancelled(&worker_should_shutdown, &filter) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            let mut state = worker_state.lock();
                            if matches!(*state, StreamState::Active)
                                && !worker_should_shutdown.load(Ordering::SeqCst)
                            {
                                *state = StreamState::Error(error);
                            }
                            break;
                        }
                    }

                    if worker_should_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                }
                worker_wake.wake();
            }
        });

        EventStream {
            filter: EventFilter::default(),
            poll_internal_waker: internal::lock_event_reader().waker(),
            stream_state,
            pending_wake,
            stream_wake_task_should_shutdown,
            task_sender,
        }
    }
}

impl EventStream {
    /// Constructs a new instance of `EventStream` that ignores key releases on Windows.
    ///
    /// This suits programs that act once for each key, such as editors and menus. If yours needs
    /// to know when a key is let go, as games, music apps and push-to-talk do, use
    /// [`EventStream::with_options`] with [`ReadOptions::with_key_releases`].
    ///
    /// Before 0.30 the stream included them. A check of `KeyEvent::kind` that was only there
    /// to skip them can go.
    ///
    /// # Examples
    ///
    /// Print events until Esc is pressed:
    ///
    /// ```no_run
    /// use std::io;
    ///
    /// use crossterm::event::{Event, EventStream, KeyCode};
    /// use futures::StreamExt;
    ///
    /// async fn print_events() -> io::Result<()> {
    ///     let mut events = EventStream::new();
    ///     while let Some(event) = events.next().await {
    ///         let event = event?;
    ///         println!("{event:?}");
    ///         if event == Event::Key(KeyCode::Esc.into()) {
    ///             break;
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn new() -> EventStream {
        EventStream::default()
    }

    /// Constructs a new instance of `EventStream` that includes key releases if `options` ask for
    /// them.
    ///
    /// Use this instead of [`EventStream::new`], which ignores releases on Windows, in an async
    /// program that needs to know when a key is let go: a game that moves a character or charges a
    /// jump while a key is down, a music app that plays a note for as long as its key is held, or
    /// push-to-talk that stops recording on release.
    ///
    /// Events that the options leave out are discarded. On Unix, the options change nothing. The
    /// terminal sends releases once you push
    /// `KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES` and
    /// `KeyboardEnhancementFlags::REPORT_EVENT_TYPES` with `PushKeyboardEnhancementFlags`, if it
    /// supports the kitty keyboard protocol.
    ///
    /// # Examples
    ///
    /// Print key presses and releases, along with all other events:
    ///
    /// ```no_run
    /// use std::io;
    ///
    /// use crossterm::event::{EventStream, ReadOptions};
    /// use futures::StreamExt;
    ///
    /// async fn print_events() -> io::Result<()> {
    ///     let options = ReadOptions::with_key_releases();
    ///     let mut events = EventStream::with_options(options);
    ///     while let Some(event) = events.next().await {
    ///         println!("{:?}", event?);
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn with_options(options: ReadOptions) -> EventStream {
        let mut stream = EventStream::default();
        stream.filter = EventFilter(options);
        stream
    }
}

/// The task to wake when the thread that waits for input finishes. A later poll replaces it, because
/// only the last task to poll a stream expects a wake.
#[derive(Debug, Default)]
struct PendingWake(Mutex<Option<TaskWaker>>);

impl PendingWake {
    /// Returns whether no task was waiting yet, so the thread must be started.
    fn register(&self, waker: &TaskWaker) -> bool {
        let waker = waker.clone();
        let previous = self.0.lock().replace(waker);
        previous.is_none()
    }

    fn wake(&self) {
        let waker = self.0.lock().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

// Note to future me
//
// We need two wakers in order to implement EventStream correctly.
//
// 1. futures::Stream waker
//
// Stream::poll_next can return Poll::Pending which means that there's no
// event available. We are going to spawn a thread with the
// poll_internal(None, &filter) call. This call blocks until an
// event is available and then we have to wake up the executor with notification
// that the task can be resumed.
//
// 2. poll_internal waker
//
// There's no event available, Poll::Pending was returned, stream waker thread
// is up and sitting in the poll_internal. User wants to drop the EventStream.
// We have to wake up the poll_internal (force it to return Ok(false)) and quit
// the thread before we drop.
impl Stream for EventStream {
    type Item = io::Result<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(result) = self.stream_state.lock().take_result() {
            return result;
        }

        match internal::poll(Some(Duration::from_secs(0)), &self.filter) {
            Ok(true) => match internal::read(&self.filter) {
                Ok(InternalEvent::Event(event)) => Poll::Ready(Some(Ok(event))),
                Err(error) => self.stream_state.lock().report_error(error),
                #[cfg(unix)]
                _ => unreachable!(),
            },
            Ok(false) => {
                let mut state = self.stream_state.lock();
                if let Some(result) = state.take_result() {
                    return result;
                }
                if self.pending_wake.register(cx.waker()) {
                    let _ = self.task_sender.send(self.filter);
                }
                Poll::Pending
            }
            Err(error) => self.stream_state.lock().report_error(error),
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.stream_wake_task_should_shutdown
            .store(true, Ordering::SeqCst);
        let _ = self.poll_internal_waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use std::task::Wake;

    use super::*;

    struct Notify(mpsc::Sender<&'static str>, &'static str);

    impl Wake for Notify {
        fn wake(self: Arc<Self>) {
            self.0.send(self.1).unwrap();
        }
    }

    #[test]
    fn pending_wake_uses_latest_waker() {
        let (tx, rx) = mpsc::channel();
        let first = TaskWaker::from(Arc::new(Notify(tx.clone(), "first")));
        let latest = TaskWaker::from(Arc::new(Notify(tx, "latest")));

        let pending_wake = PendingWake::default();
        assert!(pending_wake.register(&first));
        assert!(!pending_wake.register(&latest));
        pending_wake.wake();

        assert_eq!(rx.try_recv(), Ok("latest"));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert!(pending_wake.register(&first));
    }

    #[test]
    fn a_worker_error_only_ends_the_stream_at_eof() {
        let mut state = StreamState::Error(io::Error::other("temporary poll error"));
        let Some(Poll::Ready(Some(Err(error)))) = state.take_result() else {
            panic!("the worker error must reach the consumer");
        };
        assert_eq!(error.to_string(), "temporary poll error");
        assert!(state.take_result().is_none(), "must continue polling");

        state = StreamState::Error(io::ErrorKind::UnexpectedEof.into());
        let Some(Poll::Ready(Some(Err(error)))) = state.take_result() else {
            panic!("EOF must reach the consumer before termination");
        };
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(matches!(state.take_result(), Some(Poll::Ready(None))));
    }
}
