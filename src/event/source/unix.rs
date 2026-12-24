#[cfg(feature = "use-dev-tty")]
pub(crate) mod tty;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) mod mio;

#[cfg(feature = "use-dev-tty")]
pub(crate) use self::tty::UnixInternalEventSource;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) use self::mio::UnixInternalEventSource;

#[cfg(test)]
mod tests {
    #[cfg(feature = "use-dev-tty")]
    use std::time::Instant;
    use std::{
        io::{self, Write},
        os::unix::net::UnixStream,
        time::Duration,
    };

    use super::*;
    use crate::{
        event::{Event, KeyCode, internal::InternalEvent, source::EventSource},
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

    /// The mio source still blocks here (#692).
    #[cfg(feature = "use-dev-tty")]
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
}
