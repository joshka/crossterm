//! # Query
//!
//! Asks the terminal a question and waits for the reply.
//!
//! Describe the question by implementing [`Query`], which needs nothing from crossterm but the bytes
//! of the request and a function that recognizes the reply. Then [`ask`] it, or put several in a
//! [`QueryBatch`] so that they take one round trip.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use crossterm::{
//!     event::{EscapeSequence, SequenceKind},
//!     query::{self, Query},
//! };
//!
//! /// Asks for the background color, such as `rgb:1e1e/1e1e/2e2e`.
//! struct BackgroundColor;
//!
//! impl Query for BackgroundColor {
//!     type Reply = String;
//!
//!     fn request(&self) -> Vec<u8> {
//!         b"\x1B]11;?\x1B\\".to_vec()
//!     }
//!
//!     fn parse(&self, reply: &EscapeSequence) -> Option<String> {
//!         let color = reply.payload().strip_prefix(b"11;")?;
//!         let color = String::from_utf8(color.to_vec()).ok()?;
//!         (reply.kind() == SequenceKind::Osc).then_some(color)
//!     }
//! }
//!
//! match query::ask(BackgroundColor, Duration::from_secs(1))? {
//!     Some(color) => println!("The background is {color}"),
//!     None => println!("The terminal can't tell"),
//! }
//! # std::io::Result::Ok(())
//! ```
//!
//! ## Input while waiting
//!
//! Keys and other events that arrive while a query waits are not lost. The next
//! [`read`](crate::event::read) returns them, in order. Other threads can wait for events at the same
//! time, with `read`, [`poll`](crate::event::poll) or `EventStream`.
//!
//! ## Without waiting
//!
//! To ask without blocking, write the request to the terminal and look for the reply among the
//! events, as an [`Event::Unknown`](crate::event::Event::Unknown). [`Query::parse`] can recognize it
//! there too.
//!
//! ## Platforms
//!
//! Only Unix is supported. On Windows, queries fail with [`io::ErrorKind::Unsupported`].

use std::{any::Any, fmt, io, marker::PhantomData, time::Duration};

use crate::{
    Command,
    event::{EscapeSequence, Event},
};

/// A question for the terminal.
///
/// See the [module documentation](self) for an example.
pub trait Query: 'static {
    /// What the terminal answers.
    type Reply: 'static;

    /// The bytes to send to the terminal.
    fn request(&self) -> Vec<u8>;

    /// Reads the reply, or returns `None` if `reply` answers something else.
    ///
    /// The terminal can send replies to other queries first, so check all that identifies the
    /// reply. Don't trust its contents: some replies repeat text that another program chose.
    fn parse(&self, reply: &EscapeSequence) -> Option<Self::Reply>;
}

/// Asks for the name and version of the terminal (XTVERSION), such as `kitty(0.36.4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalVersion;

impl Query for TerminalVersion {
    type Reply = String;

    fn request(&self) -> Vec<u8> {
        b"\x1B[>0q".to_vec()
    }

    fn parse(&self, reply: &EscapeSequence) -> Option<String> {
        let version = reply
            .as_bytes()
            .starts_with(b"\x1BP>|")
            .then(|| reply.payload())?;
        String::from_utf8(version[2..].to_vec()).ok()
    }
}

/// Asks for the cursor position, as (column, row) counted from 0.
///
/// [`cursor::position`](crate::cursor::position) does the same without a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosition;

impl Query for CursorPosition {
    type Reply = (u16, u16);

    fn request(&self) -> Vec<u8> {
        b"\x1B[6n".to_vec()
    }

    /// The reply is `ESC [ row ; column R`, counted from 1.
    fn parse(&self, reply: &EscapeSequence) -> Option<(u16, u16)> {
        let text = std::str::from_utf8(reply.as_bytes()).ok()?;
        let (row, column) = text
            .strip_prefix("\x1B[")?
            .strip_suffix('R')?
            .split_once(';')?;
        let row: u16 = row.parse().ok()?;
        let column: u16 = column.parse().ok()?;
        Some((column.saturating_sub(1), row.saturating_sub(1)))
    }
}

/// Sends `query` to the terminal and waits up to `timeout` for the reply.
///
/// Returns `None` if the terminal doesn't support the query, which it usually shows without using up
/// the timeout. Fails with [`io::ErrorKind::TimedOut`] if the terminal doesn't answer at all.
pub fn ask<Q: Query>(query: Q, timeout: Duration) -> io::Result<Option<Q::Reply>> {
    let mut batch = QueryBatch::new(timeout);
    let id = batch.add(query);
    let mut replies = batch.execute()?;
    match replies.take(id) {
        None if replies.timed_out() => Err(io::ErrorKind::TimedOut.into()),
        reply => Ok(reply),
    }
}

/// Several queries that are sent together, and share one timeout.
///
/// ```no_run
/// use std::time::Duration;
///
/// use crossterm::query::{QueryBatch, TerminalVersion};
///
/// let mut batch = QueryBatch::new(Duration::from_secs(1));
/// let version = batch.add(TerminalVersion);
/// // Add more queries here.
/// let mut replies = batch.execute()?;
/// println!("{:?}", replies.take(version));
/// # std::io::Result::Ok(())
/// ```
///
/// A question that every terminal answers is sent last. When its reply comes in, queries that have no
/// reply yet are unsupported, so there is no need to wait for the timeout. It also tells late
/// replies to an earlier batch apart from replies to this one.
///
/// A batch without queries asks only that question. It waits until the terminal has handled everything
/// sent before it. Do this before starting another program, such as an editor, so that it doesn't
/// read the replies to queries that your app sent without waiting:
///
/// ```no_run
/// use std::time::Duration;
///
/// use crossterm::query::QueryBatch;
///
/// let replies = QueryBatch::new(Duration::from_secs(1)).execute()?;
/// if replies.timed_out() {
///     println!("The terminal may still send something");
/// }
/// # std::io::Result::Ok(())
/// ```
pub struct QueryBatch {
    slots: Vec<Box<dyn AnySlot>>,
    /// What to send to the terminal.
    #[cfg_attr(not(unix), allow(dead_code))]
    request: Vec<u8>,
    #[cfg_attr(not(unix), allow(dead_code))]
    timeout: Duration,
}

/// Identifies a query in a [`QueryBatch`], to get its reply.
pub struct QueryId<Q> {
    index: usize,
    query: PhantomData<fn() -> Q>,
}

/// The replies to a [`QueryBatch`].
pub struct Replies {
    slots: Vec<Box<dyn AnySlot>>,
    timed_out: bool,
}

impl QueryBatch {
    /// Creates a batch without queries. `timeout` is for the whole batch.
    pub fn new(timeout: Duration) -> Self {
        QueryBatch {
            slots: Vec::new(),
            request: Vec::new(),
            timeout,
        }
    }

    /// Adds a query.
    ///
    /// Each reply goes to the first query that accepts it and has no reply yet.
    pub fn add<Q: Query>(&mut self, query: Q) -> QueryId<Q> {
        self.request.extend(query.request());
        self.slots.push(Box::new(Slot { query, reply: None }));
        QueryId {
            index: self.slots.len() - 1,
            query: PhantomData,
        }
    }

    /// Adds a command to run between the queries, such as [`Print`](crate::style::Print).
    ///
    /// This shows what the command did. For example, this measures how wide the terminal draws a
    /// character:
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use crossterm::{query::{CursorPosition, QueryBatch}, style::Print};
    ///
    /// let mut batch = QueryBatch::new(Duration::from_secs(1));
    /// let before = batch.add(CursorPosition);
    /// batch.queue(Print("👩‍🚀"));
    /// let after = batch.add(CursorPosition);
    /// let mut replies = batch.execute()?;
    /// if let (Some(before), Some(after)) = (replies.take(before), replies.take(after)) {
    ///     println!("{} columns", after.0.saturating_sub(before.0));
    /// }
    /// # std::io::Result::Ok(())
    /// ```
    pub fn queue(&mut self, command: impl Command) {
        self.request.extend(ansi_bytes(&command));
    }

    /// Sends the queries to the terminal that input is read from, even if stdout is redirected, and
    /// waits for the replies.
    ///
    /// Running out of time is not an error, see [`Replies::timed_out`].
    pub fn execute(self) -> io::Result<Replies> {
        #[cfg(unix)]
        return unix::execute(self, &mut unix::InputTerminal);
        #[cfg(not(unix))]
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Sends the queries to `out`, for example to keep them in order with buffered output.
    ///
    /// The replies are read from the usual input, so `out` must lead to the same terminal.
    pub fn execute_to(self, out: &mut dyn io::Write) -> io::Result<Replies> {
        #[cfg(unix)]
        return unix::execute(self, out);
        #[cfg(not(unix))]
        {
            let _ = out;
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

impl Replies {
    /// Takes the reply to a query. Returns `None` if there was none, or it was taken already.
    pub fn take<Q: Query>(&mut self, id: QueryId<Q>) -> Option<Q::Reply> {
        let reply = self.slots.get_mut(id.index)?.reply();
        reply.downcast_mut::<Option<Q::Reply>>()?.take()
    }

    /// Whether time ran out. A missing reply can then mean that the terminal is slow, not only that
    /// it doesn't support the query.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }
}

impl<Q> Clone for QueryId<Q> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Q> Copy for QueryId<Q> {}

impl<Q> fmt::Debug for QueryId<Q> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("QueryId").field(&self.index).finish()
    }
}

impl fmt::Debug for QueryBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryBatch")
            .field("queries", &self.slots.len())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl fmt::Debug for Replies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replies")
            .field("queries", &self.slots.len())
            .field("timed_out", &self.timed_out)
            .finish()
    }
}

fn ansi_bytes(command: &impl Command) -> Vec<u8> {
    let mut ansi = String::new();
    // Writing to a `String` can't fail.
    let _ = command.write_ansi(&mut ansi);
    ansi.into_bytes()
}

/// A query and its reply.
struct Slot<Q: Query> {
    query: Q,
    reply: Option<Q::Reply>,
}

/// A [`Slot`] for any type of query.
#[cfg_attr(not(unix), allow(dead_code))]
trait AnySlot {
    /// Returns whether this is the reply.
    fn offer(&mut self, sequence: &EscapeSequence) -> bool;
    fn is_filled(&self) -> bool;
    fn clear(&mut self);
    /// The `Option<Q::Reply>`.
    fn reply(&mut self) -> &mut dyn Any;
}

impl<Q: Query> AnySlot for Slot<Q> {
    fn offer(&mut self, sequence: &EscapeSequence) -> bool {
        if self.reply.is_none() {
            self.reply = self.query.parse(sequence);
            return self.reply.is_some();
        }
        false
    }

    fn is_filled(&self) -> bool {
        self.reply.is_some()
    }

    fn clear(&mut self) {
        self.reply = None;
    }

    fn reply(&mut self) -> &mut dyn Any {
        &mut self.reply
    }
}

/// Sequences on their way from the thread that reads the terminal to the one that sent a query.
#[derive(Debug, Default)]
pub(crate) struct PendingReplies {
    /// Whether a query is waiting.
    active: bool,
    sequences: Vec<EscapeSequence>,
    /// The end markers that earlier queries didn't wait for. See [`Marker`].
    owed: [bool; 2],
}

/// The question at the end of a batch.
///
/// There are two, so that a reply that is late or lost can't be mistaken for the reply to the next
/// batch: that one uses the other marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    /// Primary device attributes, `ESC [ c`.
    DeviceAttributes = 0,
    /// Device status, `ESC [ 5 n`.
    DeviceStatus = 1,
}

impl Marker {
    #[cfg(unix)]
    fn request(self) -> &'static [u8] {
        match self {
            Marker::DeviceAttributes => b"\x1B[c",
            Marker::DeviceStatus => b"\x1B[5n",
        }
    }

    fn from_reply(sequence: &EscapeSequence) -> Option<Marker> {
        match sequence.as_bytes() {
            [0x1B, b'[', b'?', .., b'c'] => Some(Marker::DeviceAttributes),
            [0x1B, b'[', b'0' | b'3', b'n'] => Some(Marker::DeviceStatus),
            _ => None,
        }
    }
}

impl PendingReplies {
    /// Takes the event if it is for a query. Otherwise returns it.
    pub(crate) fn offer(&mut self, event: Event) -> Option<Event> {
        let Event::Unknown(sequence) = event else {
            return Some(event);
        };
        if self.active {
            self.sequences.push(sequence);
            return None;
        }
        if let Some(marker) = Marker::from_reply(&sequence) {
            if std::mem::take(&mut self.owed[marker as usize]) {
                return None;
            }
        }
        Some(Event::Unknown(sequence))
    }
}

#[cfg(unix)]
pub(crate) mod unix {
    use std::{
        io::{self, Write},
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };

    use parking_lot::Mutex;

    use super::{AnySlot, EscapeSequence, Marker, QueryBatch, Replies};
    use crate::{
        event::{
            Event,
            read::{EventReader, event_reader},
            sys::parser::EXPECTING_REPLY,
        },
        terminal::{
            disable_raw_mode, enable_raw_mode,
            sys::{file_descriptor::write_query, is_raw_mode_enabled},
        },
    };

    /// How long to wait for the end marker when all the replies are there. It is right behind them,
    /// unless the terminal doesn't support it.
    const MARKER_DELAY: Duration = Duration::from_millis(50);

    /// Writes queries to the terminal that input is read from.
    pub(crate) struct InputTerminal;

    impl Write for InputTerminal {
        fn write(&mut self, query: &[u8]) -> io::Result<usize> {
            write_query(query)?;
            Ok(query.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn execute(batch: QueryBatch, out: &mut dyn Write) -> io::Result<Replies> {
        if is_raw_mode_enabled() {
            return execute_raw(event_reader(), batch, out);
        }
        // Otherwise the terminal shows the reply, and holds it back until Enter is pressed.
        enable_raw_mode()?;
        let replies = execute_raw(event_reader(), batch, out);
        disable_raw_mode()?;
        replies
    }

    pub(super) fn execute_raw(
        reader: &EventReader,
        batch: QueryBatch,
        out: &mut dyn Write,
    ) -> io::Result<Replies> {
        static RUNNING: Mutex<()> = parking_lot::const_mutex(());

        let QueryBatch {
            mut slots,
            mut request,
            timeout,
        } = batch;
        let start = Instant::now();
        // One at a time, so that replies can't go to the wrong batch.
        let Some(_running) = RUNNING.try_lock_for(timeout) else {
            return Ok(Replies {
                slots,
                timed_out: true,
            });
        };
        // Fails if the terminal is closed, when opening /dev/tty would block forever on macOS.
        reader.poll(Some(Duration::ZERO), crate::event::ReadOptions::new())?;

        let mut waiting = Waiting::start(reader);
        request.extend(waiting.marker.request());
        out.write_all(&request)?;
        out.flush()?;
        waiting.sent = true;

        let mut filled_at = None;
        loop {
            // Without queries, the marker is what the caller waits for.
            if filled_at.is_none() && !slots.is_empty() && slots.iter().all(|slot| slot.is_filled())
            {
                filled_at = Some(start.elapsed());
            }
            // A slow connection can hold up the marker as long as it held up the replies.
            let limit = match filled_at {
                Some(filled_at) => timeout.min(filled_at + filled_at.max(MARKER_DELAY)),
                None => timeout,
            };
            let wait = limit.saturating_sub(start.elapsed());
            let sequences = reader.wait_for(Some(wait), |state| {
                let sequences = std::mem::take(&mut state.replies.sequences);
                (!sequences.is_empty()).then_some(sequences)
            })?;
            let Some(sequences) = sequences else {
                return Ok(Replies {
                    slots,
                    timed_out: filled_at.is_none(),
                });
            };
            for sequence in sequences {
                match waiting.accept(sequence, &mut slots) {
                    Accepted::Reply => {}
                    Accepted::LateMarker => filled_at = None,
                    Accepted::Marker => {
                        return Ok(Replies {
                            slots,
                            timed_out: false,
                        });
                    }
                }
            }
        }
    }

    /// What a sequence turned out to be.
    enum Accepted {
        Reply,
        /// The end marker of an earlier batch.
        LateMarker,
        Marker,
    }

    /// Gets the sequences that arrive until it is dropped.
    struct Waiting<'a> {
        reader: &'a EventReader,
        marker: Marker,
        sent: bool,
        /// Whether an end marker like ours arrived that belonged to an earlier batch.
        late: bool,
        done: bool,
    }

    impl<'a> Waiting<'a> {
        fn start(reader: &'a EventReader) -> Self {
            EXPECTING_REPLY.store(true, Ordering::SeqCst);
            let marker = reader.update(|state| {
                state.replies.active = true;
                match state.replies.owed {
                    [true, false] => Marker::DeviceStatus,
                    _ => Marker::DeviceAttributes,
                }
            });
            Waiting {
                reader,
                marker,
                sent: false,
                late: false,
                done: false,
            }
        }

        fn accept(&mut self, sequence: EscapeSequence, slots: &mut [Box<dyn AnySlot>]) -> Accepted {
            let marker = Marker::from_reply(&sequence);
            if let Some(marker) = marker {
                let owed = self
                    .reader
                    .update(|state| std::mem::take(&mut state.replies.owed[marker as usize]));
                if owed {
                    // The terminal answers in order, so what came before it was late too.
                    slots.iter_mut().for_each(|slot| slot.clear());
                    self.late |= marker == self.marker;
                    return Accepted::LateMarker;
                }
            }
            if slots.iter_mut().any(|slot| slot.offer(&sequence)) {
                return Accepted::Reply;
            }
            if marker == Some(self.marker) {
                self.done = true;
                return Accepted::Marker;
            }
            // Not for us. The app may know what it is.
            self.reader
                .update(|state| state.events.push_back(Event::Unknown(sequence)));
            Accepted::Reply
        }
    }

    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            EXPECTING_REPLY.store(false, Ordering::SeqCst);
            self.reader.update(|state| {
                state.replies.active = false;
                // If one marker arrived for two batches, the first batch's was most likely lost.
                // Assuming that ours is still to come would keep every later batch one behind.
                if self.sent && !self.done && !self.late {
                    state.replies.owed[self.marker as usize] = true;
                }
                let rest = std::mem::take(&mut state.replies.sequences);
                state.events.extend(rest.into_iter().map(Event::Unknown));
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::Arc,
        thread,
        time::Instant,
    };

    use serial_test::serial;

    use super::*;
    use crate::{
        event::{KeyEvent, SequenceKind, read::EventReader, source::unix::UnixInternalEventSource},
        terminal::sys::file_descriptor::FileDesc,
    };

    const TIMEOUT: Duration = Duration::from_millis(300);
    const DEVICE_ATTRIBUTES: &str = "\x1B[?62;22c";
    const DEVICE_STATUS: &str = "\x1B[0n";

    /// A color of the palette.
    struct Color(u8);

    impl Query for Color {
        type Reply = String;

        fn request(&self) -> Vec<u8> {
            format!("\x1B]4;{};?\x07", self.0).into_bytes()
        }

        fn parse(&self, reply: &EscapeSequence) -> Option<String> {
            let color = reply.payload().strip_prefix(b"4;")?;
            let (index, color) = std::str::from_utf8(color).ok()?.split_once(';')?;
            (index == self.0.to_string()).then(|| color.to_string())
        }
    }

    fn terminal() -> io::Result<(Arc<EventReader>, UnixStream)> {
        let (input, terminal) = UnixStream::pair()?;
        let source = UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;
        let reader = Arc::new(EventReader::new(Some(Box::new(source))));
        Ok((reader, terminal))
    }

    /// Asks for color 1. The reply is written up front, which is the same as a fast terminal.
    fn ask_color(reader: &EventReader) -> io::Result<(Option<String>, bool, Vec<u8>)> {
        let mut request = Vec::new();
        let mut batch = QueryBatch::new(TIMEOUT);
        let color = batch.add(Color(1));
        let mut replies = unix::execute_raw(reader, batch, &mut request)?;
        Ok((replies.take(color), replies.timed_out(), request))
    }

    #[test]
    #[serial(query)]
    fn replies_go_to_their_queries_in_any_order() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let mut request = Vec::new();
        let mut batch = QueryBatch::new(TIMEOUT);
        let ids = [1, 2, 3].map(|index| batch.add(Color(index)));

        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            write!(
                terminal,
                "a\x1B]4;3;three\x07b\x1B]4;1;one\x07{DEVICE_ATTRIBUTES}c"
            )
            .map(|()| terminal)
        });
        let mut replies = unix::execute_raw(&reader, batch, &mut request)?;
        let _terminal = answers.join().unwrap()?;

        assert_eq!(request, b"\x1B]4;1;?\x07\x1B]4;2;?\x07\x1B]4;3;?\x07\x1B[c");
        let colors = ids.map(|id| replies.take(id));
        assert_eq!(colors, [Some("one".into()), None, Some("three".into())]);
        assert!(!replies.timed_out());
        for key in ['a', 'b', 'c'] {
            assert_eq!(
                reader.read(Some(TIMEOUT), crate::event::ReadOptions::new())?,
                Some(KeyEvent::from(key).into())
            );
        }
        Ok(())
    }

    /// Issue #763. The blocked thread reads the terminal, and hands over the reply.
    #[test]
    #[serial(query)]
    fn query_works_while_another_thread_reads() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let blocked_reader = reader.clone();
        let blocked =
            thread::spawn(move || blocked_reader.read(None, crate::event::ReadOptions::new()));
        thread::sleep(Duration::from_millis(50));

        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            write!(terminal, "\x1B]4;1;one\x07{DEVICE_ATTRIBUTES}").map(|()| terminal)
        });
        let (color, timed_out, _) = ask_color(&reader)?;
        let mut terminal = answers.join().unwrap()?;
        terminal.write_all(b"a")?;

        assert_eq!((color.as_deref(), timed_out), (Some("one"), false));
        let event = blocked.join().unwrap()?;
        assert_eq!(event, Some(KeyEvent::from('a').into()));
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn late_replies_are_not_taken_for_the_next_batch() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;

        let start = Instant::now();
        let (color, timed_out, request) = ask_color(&reader)?;
        assert_eq!((color, timed_out), (None, true));
        assert!(request.ends_with(b"\x1B[c"));
        assert!(start.elapsed() >= TIMEOUT);

        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            write!(terminal, "\x1B]4;1;old\x07{DEVICE_ATTRIBUTES}")?;
            write!(terminal, "\x1B]4;1;new\x07{DEVICE_STATUS}").map(|()| terminal)
        });
        let (color, timed_out, request) = ask_color(&reader)?;
        let _terminal = answers.join().unwrap()?;
        assert_eq!((color.as_deref(), timed_out), (Some("new"), false));
        assert!(request.ends_with(b"\x1B[5n"));
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn lost_end_markers_do_not_break_later_queries() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        for _ in 0..3 {
            assert!(ask_color(&reader)?.1);
        }

        let mut recovered = 0;
        for _ in 0..4 {
            let mut answering = terminal.try_clone()?;
            let answers = thread::spawn(move || {
                thread::sleep(Duration::from_millis(20));
                // Answer both, as the test doesn't know which one was asked.
                write!(answering, "\x1B]4;1;one\x07{DEVICE_ATTRIBUTES}")
            });
            let (color, ..) = ask_color(&reader)?;
            answers.join().unwrap()?;
            recovered += usize::from(color.is_some());
        }
        assert!(recovered >= 3, "only {recovered} of 4 queries worked");
        terminal.set_nonblocking(true)?;
        assert!(terminal.read(&mut [0]).is_err());
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn empty_batch_waits_for_earlier_replies() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            write!(terminal, "\x1B]4;1;one\x07{DEVICE_ATTRIBUTES}").map(|()| terminal)
        });

        let answered = unix::execute_raw(&reader, QueryBatch::new(TIMEOUT), &mut Vec::new())?;
        let earlier_reply = reader.try_read(crate::event::ReadOptions::new());
        let _terminal = answers.join().unwrap()?;
        let unanswered = unix::execute_raw(&reader, QueryBatch::new(TIMEOUT), &mut Vec::new())?;

        assert!(!answered.timed_out());
        assert!(matches!(earlier_reply, Some(Event::Unknown(_))));
        assert!(unanswered.timed_out());
        Ok(())
    }

    /// Some terminals, such as small ones on serial lines, don't know the end marker.
    #[test]
    #[serial(query)]
    fn missing_end_marker_does_not_use_up_the_timeout() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            write!(terminal, "\x1B]4;1;one\x07").map(|()| terminal)
        });

        let start = Instant::now();
        let (color, timed_out, _) = ask_color(&reader)?;
        let mut terminal = answers.join().unwrap()?;

        assert_eq!((color.as_deref(), timed_out), (Some("one"), false));
        assert!(start.elapsed() < TIMEOUT);

        // If it was only slow, the app doesn't see it.
        write!(terminal, "{DEVICE_ATTRIBUTES}a")?;
        let event = reader.read(Some(TIMEOUT), crate::event::ReadOptions::new())?;
        assert_eq!(event, Some(KeyEvent::from('a').into()));
        Ok(())
    }

    /// The app may have sent another request itself.
    #[test]
    #[serial(query)]
    fn sequence_that_no_query_wants_is_an_event() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            write!(terminal, "\x1B]11;blue\x07{DEVICE_ATTRIBUTES}").map(|()| terminal)
        });

        let (color, timed_out, _) = ask_color(&reader)?;
        let _terminal = answers.join().unwrap()?;

        assert_eq!((color, timed_out), (None, false));
        let unknown = EscapeSequence::new(SequenceKind::Osc, b"\x1B]11;blue\x07".into(), false);
        let event = reader.read(Some(Duration::ZERO), crate::event::ReadOptions::new())?;
        assert_eq!(event, Some(Event::Unknown(unknown)));
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn terminal_version() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            write!(terminal, "\x1BP>|kitty(0.36.4)\x1B\\{DEVICE_ATTRIBUTES}").map(|()| terminal)
        });

        let mut request = Vec::new();
        let mut batch = QueryBatch::new(TIMEOUT);
        let version = batch.add(TerminalVersion);
        let mut replies = unix::execute_raw(&reader, batch, &mut request)?;
        let _terminal = answers.join().unwrap()?;

        assert_eq!(request, b"\x1B[>0q\x1B[c");
        assert_eq!(replies.take(version).as_deref(), Some("kitty(0.36.4)"));
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn commands_run_between_queries() -> io::Result<()> {
        let (reader, mut terminal) = terminal()?;
        let answers = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            write!(terminal, "\x1B[3;1R\x1B[3;3R{DEVICE_ATTRIBUTES}").map(|()| terminal)
        });

        let mut request = Vec::new();
        let mut batch = QueryBatch::new(TIMEOUT);
        let before = batch.add(CursorPosition);
        batch.queue(crate::style::Print("xx"));
        let after = batch.add(CursorPosition);
        let mut replies = unix::execute_raw(&reader, batch, &mut request)?;
        let _terminal = answers.join().unwrap()?;

        assert_eq!(request, b"\x1B[6nxx\x1B[6n\x1B[c");
        assert_eq!(replies.take(before), Some((0, 2)));
        assert_eq!(replies.take(after), Some((2, 2)));
        Ok(())
    }

    #[test]
    #[serial(query)]
    fn closed_terminal_is_an_error() -> io::Result<()> {
        let (reader, terminal) = terminal()?;
        drop(terminal);

        let error = ask_color(&reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        Ok(())
    }
}
