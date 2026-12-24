#[cfg(feature = "use-dev-tty")]
pub(crate) mod tty;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) mod mio;

#[cfg(feature = "use-dev-tty")]
pub(crate) use self::tty::UnixInternalEventSource;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) use self::mio::UnixInternalEventSource;

use std::{
    io,
    time::{Duration, Instant},
};

use crate::event::{sys::unix::parser::Parser, timeout::PollTimeout};
use crate::terminal::sys::file_descriptor::FileDesc;

/// Whether `fd` has input that can be read without blocking.
fn has_unread_input(fd: &FileDesc<'_>) -> bool {
    rustix::io::ioctl_fionread(fd).is_ok_and(|bytes| bytes > 0)
}

/// How long to wait for input: until time is up, or until an unfinished sequence is given up on.
fn next_wait(timeout: &PollTimeout, parser: &Parser) -> Option<Duration> {
    let release = parser
        .deadline()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()));
    match (timeout.leftover(), release) {
        (Some(timeout), Some(release)) => Some(timeout.min(release)),
        (timeout, release) => timeout.or(release),
    }
}

/// The error for a terminal that has gone away, for example because its window was closed.
fn input_closed_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the terminal was closed or its input ended",
    )
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        os::unix::net::UnixStream,
    };

    use super::*;
    use crate::{
        event::{
            Event, KeyCode, KeyEvent, KeyModifiers, internal::InternalEvent, source::EventSource,
        },
        terminal::sys::file_descriptor::FileDesc,
    };

    /// The input is ready before the read, so this only blocks if the source ignores it.
    #[test]
    fn try_read_accepts_the_longest_timeout() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"x")?;
        let event = source.try_read(Some(Duration::MAX))?;

        let expected = Event::Key(KeyCode::Char('x').into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    /// Long enough for input that's already waiting. A missing event fails the test, not hangs it.
    const TIMEOUT: Option<Duration> = Some(Duration::from_secs(1));

    const ESC: KeyEvent = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    const ALT_ESC: KeyEvent = KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT);
    const ALT_UP: KeyEvent = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    const X: KeyEvent = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);

    #[test]
    fn three_escapes_in_one_read_are_two_keys() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"\x1B\x1B\x1B")?;
        let first = source.try_read(TIMEOUT)?;
        let second = source.try_read(TIMEOUT)?;

        assert_eq!(first, Some(InternalEvent::Event(ALT_ESC.into())));
        assert_eq!(second, Some(InternalEvent::Event(ESC.into())));
        Ok(())
    }

    #[test]
    fn key_after_alt_esc_is_kept() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"\x1B\x1Bx")?;
        let first = source.try_read(TIMEOUT)?;
        let second = source.try_read(TIMEOUT)?;

        assert_eq!(first, Some(InternalEvent::Event(ALT_ESC.into())));
        assert_eq!(second, Some(InternalEvent::Event(X.into())));
        Ok(())
    }

    #[test]
    fn alt_up_with_escape_prefix_is_one_key() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"\x1B\x1B[A")?;
        let event = source.try_read(TIMEOUT)?;

        assert_eq!(event, Some(InternalEvent::Event(ALT_UP.into())));
        Ok(())
    }

    #[test]
    fn zero_timeout_returns_unread_input() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"a")?;
        let event = source.try_read(Some(Duration::ZERO))?;

        let expected = Event::Key(KeyCode::Char('a').into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    /// One read from the terminal can hold several events. The later ones wait in the parser.
    #[test]
    fn zero_timeout_returns_buffered_event() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"ab")?;
        source.try_read(None)?;
        let event = source.try_read(Some(Duration::ZERO))?;

        let expected = Event::Key(KeyCode::Char('b').into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    /// The whole paste is one event, but it takes several reads to collect.
    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn zero_timeout_returns_paste_longer_than_one_read() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        let text = "x".repeat(3000);
        write!(terminal, "\x1b[200~{text}\x1b[201~")?;
        let event = source.try_read(Some(Duration::ZERO))?;

        assert_eq!(event, Some(InternalEvent::Event(Event::Paste(text))));
        Ok(())
    }

    #[test]
    fn unfinished_sequence_does_not_block() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        // Makes a blocked read fail the test instead of hanging it.
        let blocked = Duration::from_secs(1);
        input.set_read_timeout(Some(blocked))?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"\x1b[")?;
        let start = Instant::now();
        let event = source.try_read(Some(Duration::ZERO))?;
        assert_eq!(event, None);
        assert!(start.elapsed() < blocked);

        terminal.write_all(b"A")?;
        let event = source.try_read(Some(Duration::ZERO))?;
        let expected = Event::Key(KeyCode::Up.into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    /// Nothing else arrives, so the read must stop waiting by itself.
    #[test]
    fn blocked_read_gives_up_on_an_unfinished_sequence() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"\x1b]")?;
        let event = source.try_read(Some(Duration::from_secs(10)))?;

        let expected = Event::Key(KeyEvent::alt(']'));
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    /// The input is longer than one read, and no more arrives to announce the rest.
    #[test]
    fn input_longer_than_one_read_is_not_stranded() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(&[b'x'; 1024])?;
        terminal.write_all(b"y")?;
        for _ in 0..1024 {
            source.try_read(Some(Duration::ZERO))?;
        }
        let event = source.try_read(Some(Duration::ZERO))?;

        let expected = Event::Key(KeyCode::Char('y').into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        Ok(())
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn wake_does_not_strand_input_that_arrives_with_it() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        source.waker().wake()?;
        terminal.write_all(b"a")?;
        // The two sources return the key and the wake in a different order.
        let results = [
            source.try_read(Some(Duration::ZERO)),
            source.try_read(Some(Duration::ZERO)),
        ];

        let key = InternalEvent::Event(Event::Key(KeyCode::Char('a').into()));
        let has_key = results
            .iter()
            .any(|r| matches!(r, Ok(Some(event)) if *event == key));
        let has_wake = results
            .iter()
            .any(|r| matches!(r, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        assert!(has_key && has_wake, "{results:?}");
        Ok(())
    }

    #[test]
    fn closed_terminal_is_an_error_every_time() -> io::Result<()> {
        let (input, mut terminal) = UnixStream::pair()?;
        let mut source =
            UnixInternalEventSource::from_file_descriptor(FileDesc::Owned(input.into()))?;

        terminal.write_all(b"a")?;
        drop(terminal);
        let event = source.try_read(Some(Duration::ZERO))?;
        let first = source.try_read(None).unwrap_err();
        let second = source.try_read(None).unwrap_err();

        let expected = Event::Key(KeyCode::Char('a').into());
        assert_eq!(event, Some(InternalEvent::Event(expected)));
        assert_eq!(first.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(second.kind(), io::ErrorKind::UnexpectedEof);
        Ok(())
    }
}
