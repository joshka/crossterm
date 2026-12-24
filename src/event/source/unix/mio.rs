use std::{collections::VecDeque, io, time::Duration};

use mio::{Events, Interest, Poll, Token, unix::SourceFd};
use signal_hook_mio::v1_0::Signals;

#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    Event,
    internal::InternalEvent,
    source::{
        EventSource,
        unix::{has_unread_input, input_closed_error},
    },
    sys::unix::parse::parse_event,
    timeout::PollTimeout,
};
use crate::terminal::sys::file_descriptor::{FileDesc, tty_fd};

// Tokens to identify file descriptor
const TTY_TOKEN: Token = Token(0);
const SIGNAL_TOKEN: Token = Token(1);
#[cfg(feature = "event-stream")]
const WAKE_TOKEN: Token = Token(2);

// I (@zrzka) wasn't able to read more than 1_022 bytes when testing
// reading on macOS/Linux -> we don't need bigger buffer and 1k of bytes
// is enough.
const TTY_BUFFER_SIZE: usize = 1_024;

pub(crate) struct UnixInternalEventSource {
    poll: Poll,
    events: Events,
    parser: Parser,
    tty_buffer: [u8; TTY_BUFFER_SIZE],
    tty_fd: FileDesc<'static>,
    /// Whether the tty has input that can be read without blocking. Mio reports new input once
    /// (it is edge-triggered), so this must stay set until everything is read.
    tty_ready: bool,
    /// Whether the terminal has gone away. Reads no longer block, and fail once nothing is left.
    tty_closed: bool,
    signals: Signals,
    #[cfg(feature = "event-stream")]
    waker: Waker,
}

impl UnixInternalEventSource {
    pub fn new() -> io::Result<Self> {
        UnixInternalEventSource::from_file_descriptor(tty_fd()?)
    }

    pub(crate) fn from_file_descriptor(input_fd: FileDesc<'static>) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry();

        let tty_raw_fd = input_fd.raw_fd();
        let mut tty_ev = SourceFd(&tty_raw_fd);
        registry.register(&mut tty_ev, TTY_TOKEN, Interest::READABLE)?;

        let mut signals = Signals::new([signal_hook::consts::SIGWINCH])?;
        registry.register(&mut signals, SIGNAL_TOKEN, Interest::READABLE)?;

        #[cfg(feature = "event-stream")]
        let waker = Waker::new(registry, WAKE_TOKEN)?;

        Ok(UnixInternalEventSource {
            poll,
            events: Events::with_capacity(3),
            parser: Parser::default(),
            tty_buffer: [0u8; TTY_BUFFER_SIZE],
            tty_fd: input_fd,
            tty_ready: false,
            tty_closed: false,
            signals,
            #[cfg(feature = "event-stream")]
            waker,
        })
    }
}

impl UnixInternalEventSource {
    /// Reads from the tty once. The tty can block, so a second read is only safe if input is left.
    fn read_tty(&mut self) -> io::Result<()> {
        match self.tty_fd.read(&mut self.tty_buffer) {
            // Still ready, so the caller reads again.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Stay ready, so that later calls fail too. Mio reports the hangup only once.
            Ok(0) | Err(_) if self.tty_closed => return Err(input_closed_error()),
            Ok(read_count) => {
                let more = read_count == TTY_BUFFER_SIZE;
                self.parser.advance(&self.tty_buffer[..read_count], more);
                self.tty_ready = self.tty_closed || has_unread_input(&self.tty_fd);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.tty_ready = false,
            Err(e) => {
                self.tty_ready = false;
                return Err(e);
            }
        }
        Ok(())
    }
}

impl EventSource for UnixInternalEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        if let Some(event) = self.parser.next() {
            return Ok(Some(event));
        }

        let timeout = PollTimeout::new(timeout);

        loop {
            // Check for a resize or a wake even if there is already input to read.
            let wait = if self.tty_ready {
                Some(Duration::ZERO)
            } else {
                timeout.leftover()
            };
            if let Err(e) = self.poll.poll(&mut self.events, wait) {
                // Mio will throw an interrupted error in case of cursor position retrieval. We need
                // to retry until it succeeds. Previous versions of Mio (< 0.7)
                // would automatically retry the poll call if it was interrupted (if EINTR was
                // returned). https://docs.rs/mio/0.7.0/mio/struct.Poll.html#notes
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                } else {
                    return Err(e);
                }
            };

            // Handle every token before returning. Mio doesn't report a skipped one again.
            let mut resized = false;
            #[cfg(feature = "event-stream")]
            let mut woken = false;
            for event in self.events.iter() {
                match event.token() {
                    TTY_TOKEN => {
                        self.tty_ready = true;
                        self.tty_closed |= event.is_read_closed() || event.is_error();
                    }
                    SIGNAL_TOKEN => {
                        resized =
                            self.signals.pending().next() == Some(signal_hook::consts::SIGWINCH);
                    }
                    #[cfg(feature = "event-stream")]
                    WAKE_TOKEN => woken = true,
                    _ => unreachable!("Synchronize Evented handle registration & token handling"),
                }
            }

            if resized {
                let (width, height) = crate::terminal::size()?;
                let resize = InternalEvent::Event(Event::Resize(width, height));
                self.parser.internal_events.push_back(resize);
            }
            if self.tty_ready {
                self.read_tty()?;
            }

            // Events that arrived with the wake stay in the parser for the next call.
            #[cfg(feature = "event-stream")]
            if woken {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Poll operation was woken up by `Waker::wake`",
                ));
            }

            if let Some(event) = self.parser.next() {
                return Ok(Some(event));
            }

            // Read all the waiting input even if time is up, so that a zero timeout can return a
            // paste that is longer than one read.
            if !self.tty_ready && timeout.elapsed() {
                return Ok(None);
            }
        }
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

//
// Following `Parser` structure exists for two reasons:
//
//  * mimic anes Parser interface
//  * move the advancing, parsing, ... stuff out of the `try_read` method
//
#[derive(Debug)]
struct Parser {
    buffer: Vec<u8>,
    internal_events: VecDeque<InternalEvent>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            // This buffer is used for -> 1 <- ANSI escape sequence. Are we
            // aware of any ANSI escape sequence that is bigger? Can we make
            // it smaller?
            //
            // Probably not worth spending more time on this as "there's a plan"
            // to use the anes crate parser.
            buffer: Vec::with_capacity(256),
            // TTY_BUFFER_SIZE is 1_024 bytes. How many ANSI escape sequences can
            // fit? What is an average sequence length? Let's guess here
            // and say that the average ANSI escape sequence length is 8 bytes. Thus
            // the buffer size should be 1024/8=128 to avoid additional allocations
            // when processing large amounts of data.
            //
            // There's no need to make it bigger, because when you look at the `try_read`
            // method implementation, all events are consumed before the next TTY_BUFFER
            // is processed -> events pushed.
            internal_events: VecDeque::with_capacity(128),
        }
    }
}

impl Parser {
    fn advance(&mut self, buffer: &[u8], more: bool) {
        for (idx, byte) in buffer.iter().enumerate() {
            let next = buffer.get(idx + 1);
            let mut more = next.is_some() || more;

            self.buffer.push(*byte);

            // After ESC ESC, only `[` or `O` can continue the same key, such as Alt+Up. Any other
            // byte is the next key.
            if self.buffer == b"\x1B\x1B" {
                more = next.map_or(more, |next| matches!(next, b'[' | b'O'));
            }

            match parse_event(&self.buffer, more) {
                Ok(Some(ie)) => {
                    self.internal_events.push_back(ie);
                    self.buffer.clear();
                }
                Ok(None) => {
                    // Event can't be parsed, because we don't have enough bytes for
                    // the current sequence. Keep the buffer and process next bytes.
                }
                Err(_) => {
                    // Event can't be parsed (not enough parameters, parameter is not a number,
                    // ...). Clear the buffer and continue with another
                    // sequence.
                    self.buffer.clear();
                }
            }
        }
    }
}

impl Iterator for Parser {
    type Item = InternalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.internal_events.pop_front()
    }
}
