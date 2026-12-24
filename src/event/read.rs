//! Shares one event source between everything that waits for input.

use std::{
    collections::VecDeque,
    io,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use parking_lot::{Condvar, Mutex};

#[cfg(unix)]
use crate::event::source::unix::UnixInternalEventSource as Source;
#[cfg(windows)]
use crate::event::source::windows::WindowsEventSource as Source;
#[cfg(all(feature = "event-stream", any(unix, windows)))]
use crate::event::sys::Waker;
use crate::event::{
    Event, KeyCode, ReadOptions, internal::InternalEvent, source::EventSource, timeout::PollTimeout,
};
use crate::query::PendingReplies;

/// How long no key may arrive before [`EventReader::discard_input`] takes it that none will.
const QUIET_TIME: Duration = Duration::from_millis(20);

/// The same after an Esc key. It may be the first half of a key with Alt, and the other half looks
/// like an answer to the app's question.
const QUIET_TIME_AFTER_ESC: Duration = Duration::from_millis(100);

/// The reader for the terminal. There can be only one, because input can't be read twice.
pub(crate) fn event_reader() -> &'static EventReader {
    static EVENT_READER: OnceLock<EventReader> = OnceLock::new();
    EVENT_READER.get_or_init(|| {
        #[cfg(any(unix, windows))]
        let source = Source::new()
            .ok()
            .map(|source| Box::new(source) as Box<dyn EventSource>);
        #[cfg(not(any(unix, windows)))]
        let source = None;
        EventReader::new(source)
    })
}

/// Reads events for several threads at once.
///
/// Only one thread at a time can wait for the terminal. It hands what it reads to whoever wants it:
/// events go to a queue, and replies to the query that is waiting for them. The other threads wait
/// for `changed`. This way a query works while another thread is blocked in `read`, or while an
/// `EventStream` waits for input (#763).
pub(crate) struct EventReader {
    source: Mutex<Option<Box<dyn EventSource>>>,
    #[cfg(all(feature = "event-stream", any(unix, windows)))]
    waker: Option<Waker>,
    state: Mutex<State>,
    /// Notified after the source was read, when `state` has changed and the source is free.
    changed: Condvar,
}

/// What was read, and not used yet.
#[derive(Default)]
pub(crate) struct State {
    pub(crate) events: VecDeque<Event>,
    pub(crate) replies: PendingReplies,
    /// How many threads are in [`EventReader::discard_input`]. They need the source, and any input
    /// that another thread reads meanwhile is dropped.
    discarding: usize,
}

impl EventReader {
    pub(crate) fn new(source: Option<Box<dyn EventSource>>) -> Self {
        EventReader {
            #[cfg(all(feature = "event-stream", any(unix, windows)))]
            waker: source.as_ref().map(|source| source.waker()),
            source: Mutex::new(source),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Waits until there is an event, and returns whether there is one.
    ///
    /// `None` waits forever, and so does a timeout too long for [`PollTimeout`]. Events that the
    /// options leave out stay in the queue, because the read that follows may ask for them.
    pub(crate) fn poll(&self, timeout: Option<Duration>, options: ReadOptions) -> io::Result<bool> {
        let event = self.wait_for(timeout, |state| state.has_event(options).then_some(()))?;
        Ok(event.is_some())
    }

    /// Waits until there is an event, unless [`EventReader::cancel`] is called with `cancelled`.
    #[cfg_attr(
        not(all(feature = "event-stream", any(unix, windows))),
        allow(dead_code)
    )]
    pub(crate) fn poll_unless_cancelled(
        &self,
        cancelled: &AtomicBool,
        options: ReadOptions,
    ) -> io::Result<()> {
        self.wait_for(None, |state| {
            (state.has_event(options) || cancelled.load(Ordering::SeqCst)).then_some(())
        })?;
        Ok(())
    }

    /// Waits for an event and takes it. Returns `None` if there is none in time.
    pub(crate) fn read(
        &self,
        timeout: Option<Duration>,
        options: ReadOptions,
    ) -> io::Result<Option<Event>> {
        self.wait_for(timeout, |state| state.take_event(options))
    }

    /// Takes an event that was already read.
    pub(crate) fn try_read(&self, options: ReadOptions) -> Option<Event> {
        self.state.lock().take_event(options)
    }

    /// Changes the state directly.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = change(&mut self.state.lock());
        self.changed.notify_all();
        result
    }

    /// Ends a [`EventReader::poll_unless_cancelled`] in another thread.
    #[cfg(all(feature = "event-stream", any(unix, windows)))]
    pub(crate) fn cancel(&self, cancelled: &AtomicBool) {
        cancelled.store(true, Ordering::SeqCst);
        if let Some(waker) = &self.waker {
            let _ = waker.wake();
        }
        // Take the lock, so that a thread that has just checked `cancelled` is waiting by now.
        self.update(|_| ());
    }

    /// Drops the input so far, and returns whether it ended in time.
    pub(crate) fn discard_input(&self, timeout: Duration) -> io::Result<bool> {
        if cfg!(not(any(unix, windows))) {
            return Err(unsupported());
        }

        self.update(|state| {
            state.discarding += 1;
            state.events.retain(|event| !event.is_input());
        });
        // A thread that is waiting for input has the source. Make it look at `discarding`.
        #[cfg(all(feature = "event-stream", any(unix, windows)))]
        if let Some(waker) = &self.waker {
            let _ = waker.wake();
        }
        let result = self.discard_until_quiet(timeout);
        self.update(|state| state.discarding -= 1);
        result
    }

    fn discard_until_quiet(&self, timeout: Duration) -> io::Result<bool> {
        let deadline = PollTimeout::new(Some(timeout));
        let Some(mut source) = self.source.try_lock_for(timeout) else {
            return Ok(false);
        };
        let Some(source) = source.as_mut() else {
            return Err(no_source());
        };

        let mut quiet = PollTimeout::new(Some(Duration::ZERO));
        // The parser gave up on a sequence. If the rest of it is only late, it looks like keys.
        let mut cut_short = false;
        loop {
            let unfinished = cut_short || source.has_unfinished_input();
            let wait = match quiet.leftover() {
                _ if unfinished => QUIET_TIME,
                quiet => quiet.unwrap_or_default(),
            };
            let wait = deadline.leftover().map_or(wait, |left| left.min(wait));
            match source.try_read(Some(wait)) {
                Ok(Some(InternalEvent::Event(event))) => {
                    let quiet_time = match &event {
                        Event::Key(key) if key.code == KeyCode::Esc => Some(QUIET_TIME_AFTER_ESC),
                        // Mouse events arrive whole, and a moving mouse would never be quiet.
                        Event::Mouse(_) => None,
                        event => event.is_input().then_some(QUIET_TIME),
                    };
                    if quiet_time.is_some() {
                        quiet = PollTimeout::new(quiet_time);
                    }
                    if let Event::Unknown(sequence) = &event {
                        cut_short |= sequence.is_truncated();
                    }
                    self.update(|state| state.add(event));
                }
                Ok(None) if quiet.elapsed() && !cut_short && !source.has_unfinished_input() => {
                    return Ok(true);
                }
                Ok(None) if deadline.elapsed() => {
                    source.discard_unfinished_input();
                    return Ok(false);
                }
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Reads the terminal until `ready` returns a value or time is up.
    pub(crate) fn wait_for<T>(
        &self,
        timeout: Option<Duration>,
        mut ready: impl FnMut(&mut State) -> Option<T>,
    ) -> io::Result<Option<T>> {
        // `PollTimeout` reads the clock, which panics on wasm32-unknown-unknown.
        if cfg!(not(any(unix, windows))) {
            return Err(unsupported());
        }

        let timeout = PollTimeout::new(timeout);
        let mut state = self.state.lock();
        loop {
            if let Some(value) = ready(&mut state) {
                return Ok(Some(value));
            }

            // Whoever has the source needs `state` to release it. So if it's taken, that thread
            // can't notify `changed` before this one waits for it.
            let source = match state.discarding {
                0 => self.source.try_lock(),
                _ => None,
            };
            let Some(mut source) = source else {
                let Some(wait) = timeout.leftover() else {
                    self.changed.wait(&mut state);
                    continue;
                };
                if wait.is_zero() {
                    return Ok(None);
                }
                self.changed.wait_for(&mut state, wait);
                continue;
            };
            drop(state);
            let result = match source.as_mut() {
                Some(source) => source.try_read(timeout.leftover()),
                None => Err(no_source()),
            };
            state = self.state.lock();
            drop(source);
            self.changed.notify_all();

            match result {
                // This may be for another thread, with more input behind it. Look at all of the
                // input before giving up.
                Ok(Some(InternalEvent::Event(event))) => state.add(event),
                Ok(None) if timeout.elapsed() => return Ok(ready(&mut state)),
                Ok(None) => {}
                // The waker was used, to make a thread look at its `ready` again.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "reading events is not supported on this platform",
    )
}

fn no_source() -> io::Error {
    io::Error::other("Failed to initialize input reader")
}

impl State {
    fn has_event(&self, options: ReadOptions) -> bool {
        self.events.iter().any(|event| options.includes(event))
    }

    /// Takes the next event that the options include, and drops the ones before it.
    fn take_event(&mut self, options: ReadOptions) -> Option<Event> {
        while let Some(event) = self.events.pop_front() {
            if options.includes(&event) {
                return Some(event);
            }
        }
        None
    }

    fn add(&mut self, event: Event) {
        if self.discarding > 0 && event.is_input() {
            return;
        }
        if let Some(event) = self.replies.offer(event) {
            self.events.push_back(event);
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{io::Write, os::unix::net::UnixStream, sync::Arc, thread};

    use super::*;
    use crate::event::{EscapeSequence, SequenceKind};
    #[cfg(unix)]
    use crate::{event::KeyEvent, terminal::sys::file_descriptor::FileDesc};

    const EVENT: Event = Event::Resize(10, 10);

    #[test]
    fn reading_fails_without_a_source() {
        let reader = EventReader::new(None);

        assert!(reader.poll(None, ReadOptions::new()).is_err());
        assert!(
            reader
                .poll(Some(Duration::ZERO), ReadOptions::new())
                .is_err()
        );
        assert!(reader.read(None, ReadOptions::new()).is_err());
    }

    #[test]
    fn queued_event_needs_no_source() {
        let reader = EventReader::new(None);
        reader.update(|state| state.events.push_back(EVENT));

        assert!(reader.poll(None, ReadOptions::new()).unwrap());
        assert_eq!(reader.read(None, ReadOptions::new()).unwrap(), Some(EVENT));
        assert_eq!(reader.try_read(ReadOptions::new()), None);
    }

    #[test]
    #[cfg(windows)]
    fn poll_without_releases_keeps_them_for_a_read_that_asks() {
        let mut release = crate::event::KeyEvent::from('a');
        release.kind = crate::event::KeyEventKind::Release;
        let release = Event::Key(release);
        let reader = EventReader::new(None);
        reader.update(|state| state.events.extend([release.clone(), EVENT]));

        let ready = reader.poll(None, ReadOptions::new()).unwrap();
        let event = reader.try_read(ReadOptions::with_key_releases());

        assert!(ready);
        assert_eq!(event, Some(release));
    }

    #[test]
    fn poll_times_out_without_events() {
        let reader = EventReader::new(Some(Box::new(FakeSource::default())));

        assert!(
            !reader
                .poll(Some(Duration::ZERO), ReadOptions::new())
                .unwrap()
        );
    }

    #[test]
    fn all_events_are_read() {
        let source = FakeSource {
            events: [EVENT, EVENT, EVENT].into(),
            error: None,
        };
        let reader = EventReader::new(Some(Box::new(source)));

        assert!(reader.poll(None, ReadOptions::new()).unwrap());
        assert!(
            reader
                .poll(Some(Duration::ZERO), ReadOptions::new())
                .unwrap()
        );
        for _ in 0..3 {
            assert_eq!(reader.read(None, ReadOptions::new()).unwrap(), Some(EVENT));
        }
        assert!(
            !reader
                .poll(Some(Duration::ZERO), ReadOptions::new())
                .unwrap()
        );
    }

    #[test]
    fn error_is_returned_and_reading_can_continue() {
        let source = FakeSource {
            events: [EVENT, EVENT].into(),
            error: Some(io::Error::other("broken")),
        };
        let reader = EventReader::new(Some(Box::new(source)));

        assert_eq!(reader.read(None, ReadOptions::new()).unwrap(), Some(EVENT));
        assert_eq!(
            reader
                .read(None, ReadOptions::new())
                .unwrap_err()
                .to_string(),
            "broken"
        );
        assert_eq!(reader.read(None, ReadOptions::new()).unwrap(), Some(EVENT));
    }

    #[derive(Default)]
    struct FakeSource {
        events: VecDeque<Event>,
        /// Returned before the last event.
        error: Option<io::Error>,
    }

    impl EventSource for FakeSource {
        fn try_read(&mut self, _timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
            if self.events.len() <= 1 {
                if let Some(error) = self.error.take() {
                    return Err(error);
                }
            }
            Ok(self.events.pop_front().map(InternalEvent::Event))
        }

        fn has_unfinished_input(&self) -> bool {
            false
        }

        fn discard_unfinished_input(&mut self) {}

        #[cfg(all(feature = "event-stream", any(unix, windows)))]
        fn waker(&self) -> Waker {
            #[cfg(unix)]
            return source().unwrap().0.waker();
            #[cfg(windows)]
            return Waker::new().unwrap();
        }
    }

    #[cfg(unix)]
    fn source() -> io::Result<(Source, UnixStream)> {
        let (input, terminal) = UnixStream::pair()?;
        let source = Source::from_file_descriptor(FileDesc::Owned(input.into()))?;
        Ok((source, terminal))
    }

    /// The way an app drains its input: poll, read one event, and poll again until nothing is left.
    #[cfg(unix)]
    #[test]
    fn zero_timeout_polls_drain_waiting_input() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = EventReader::new(Some(Box::new(source)));

        terminal.write_all(b"ab")?;
        // Polling twice doesn't use up the event.
        assert!(reader.poll(Some(Duration::ZERO), ReadOptions::new())?);
        assert!(reader.poll(Some(Duration::ZERO), ReadOptions::new())?);
        assert_eq!(
            reader.read(None, ReadOptions::new())?,
            Some(KeyEvent::from('a').into())
        );
        // `b` was read from the terminal together with `a`.
        assert!(reader.poll(Some(Duration::ZERO), ReadOptions::new())?);
        assert_eq!(
            reader.read(None, ReadOptions::new())?,
            Some(KeyEvent::from('b').into())
        );
        assert!(!reader.poll(Some(Duration::ZERO), ReadOptions::new())?);
        Ok(())
    }

    /// One thread reads the terminal for both, so a poll must keep to its own timeout and a second
    /// reader must take over when the first one is done.
    #[cfg(unix)]
    #[test]
    fn several_threads_can_wait() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = Arc::new(EventReader::new(Some(Box::new(source))));

        let blocked: Vec<_> = (0..2)
            .map(|_| {
                let reader = reader.clone();
                thread::spawn(move || reader.read(None, ReadOptions::new()))
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        assert!(!reader.poll(Some(Duration::from_millis(10)), ReadOptions::new())?);
        terminal.write_all(b"a")?;
        thread::sleep(Duration::from_millis(50));
        terminal.write_all(b"\r")?;

        let mut events: Vec<_> = blocked
            .into_iter()
            .map(|thread| thread.join().unwrap().unwrap())
            .collect();
        events.sort();
        let mut expected = [
            Some(Event::from(KeyEvent::from('a'))),
            Some(KeyEvent::from(KeyCode::Enter).into()),
        ];
        expected.sort();
        assert_eq!(events, expected);
        Ok(())
    }

    /// One thread waits for the terminal and the other for the first one. Both must stop.
    #[cfg(all(unix, feature = "event-stream"))]
    #[test]
    fn cancelled_poll_returns() -> io::Result<()> {
        let (source, _terminal) = source()?;
        let reader = Arc::new(EventReader::new(Some(Box::new(source))));
        let cancelled = [(); 2].map(|_| Arc::new(AtomicBool::new(false)));

        let blocked = cancelled.clone().map(|cancelled| {
            let reader = reader.clone();
            thread::spawn(move || reader.poll_unless_cancelled(&cancelled, ReadOptions::new()))
        });
        thread::sleep(Duration::from_millis(50));
        for cancelled in &cancelled {
            reader.cancel(cancelled);
        }

        for thread in blocked {
            thread.join().unwrap()?;
        }
        Ok(())
    }

    #[test]
    fn discard_input_keeps_other_events() {
        let key = Event::from(crate::event::KeyEvent::from('a'));
        let source = FakeSource {
            events: [key.clone(), Event::FocusLost, key.clone()].into(),
            error: None,
        };
        let reader = EventReader::new(Some(Box::new(source)));
        reader.update(|state| state.events.extend([key.clone(), EVENT, key]));

        assert!(reader.discard_input(Duration::from_secs(5)).unwrap());

        assert_eq!(reader.try_read(ReadOptions::new()), Some(EVENT));
        assert_eq!(reader.try_read(ReadOptions::new()), Some(Event::FocusLost));
        assert_eq!(reader.try_read(ReadOptions::new()), None);
    }

    /// The rest of the reply may be on its way, and it would look like keys.
    #[test]
    fn discard_input_fails_after_a_reply_that_was_cut_short() {
        let reply = b"\x1B]10;rgb:".to_vec();
        let reply = EscapeSequence::new(SequenceKind::Osc, reply, true);
        let source = FakeSource {
            events: [Event::Unknown(reply)].into(),
            error: None,
        };
        let reader = EventReader::new(Some(Box::new(source)));

        assert!(!reader.discard_input(Duration::from_millis(1)).unwrap());
        assert!(reader.discard_input(Duration::from_millis(1)).unwrap());
    }

    /// The Enter key after the paste would answer the app's question.
    #[cfg(all(unix, feature = "bracketed-paste"))]
    #[test]
    fn discard_input_waits_for_the_end_of_a_paste() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = EventReader::new(Some(Box::new(source)));

        terminal.write_all(b"\x1B[200~one")?;
        let typing = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            terminal.write_all(b"\rtwo\x1B[201~\r")?;
            io::Result::Ok(terminal)
        });
        assert!(reader.discard_input(Duration::from_secs(5))?);

        let mut terminal = typing.join().unwrap()?;
        terminal.write_all(b"y")?;
        let event = reader.read(None, ReadOptions::new())?;
        assert_eq!(event, Some(KeyEvent::from('y').into()));
        Ok(())
    }

    #[cfg(all(unix, feature = "bracketed-paste"))]
    #[test]
    fn discard_input_drops_a_paste_that_ends_too_late() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = EventReader::new(Some(Box::new(source)));

        terminal.write_all(b"\x1B[200~one")?;
        assert!(!reader.discard_input(Duration::from_millis(10))?);

        terminal.write_all(b"\rtwo\x1B[201~y")?;
        let event = reader.read(None, ReadOptions::new())?;
        assert_eq!(event, Some(KeyEvent::from('y').into()));
        Ok(())
    }

    /// The terminal can send Alt+Y as two writes, and `y` alone would be an answer.
    #[cfg(unix)]
    #[test]
    fn discard_input_waits_for_the_second_half_of_a_key() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = EventReader::new(Some(Box::new(source)));

        terminal.write_all(b"\x1B")?;
        let typing = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            terminal.write_all(b"y").map(|()| terminal)
        });
        assert!(reader.discard_input(Duration::from_secs(5))?);

        let _terminal = typing.join().unwrap()?;
        let event = reader.read(Some(Duration::ZERO), ReadOptions::new())?;
        assert_eq!(event, None);
        Ok(())
    }

    #[cfg(all(unix, feature = "event-stream"))]
    #[test]
    fn discard_input_works_while_another_thread_waits() -> io::Result<()> {
        let (source, mut terminal) = source()?;
        let reader = Arc::new(EventReader::new(Some(Box::new(source))));
        let waiting = thread::spawn({
            let reader = reader.clone();
            move || reader.read(None, ReadOptions::new())
        });
        thread::sleep(Duration::from_millis(50));

        assert!(reader.discard_input(Duration::from_secs(5))?);

        terminal.write_all(b"y")?;
        let event = waiting.join().unwrap()?;
        assert_eq!(event, Some(KeyEvent::from('y').into()));
        Ok(())
    }
}
