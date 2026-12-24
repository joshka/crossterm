use std::{io, os::unix::net::UnixStream, time::Duration};

use rustix::fd::{AsFd, AsRawFd};

use signal_hook::low_level::pipe;

use crate::event::Event;
use crate::event::timeout::PollTimeout;
use filedescriptor::{POLLERR, POLLHUP, POLLIN, poll, pollfd};

#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    internal::InternalEvent,
    source::{
        EventSource,
        unix::{has_unread_input, input_closed_error},
    },
    sys::parser::Parser,
};
use crate::terminal::sys::file_descriptor::{FileDesc, tty_fd};

/// Holds a prototypical Waker and a receiver we can wait on when doing select().
#[cfg(feature = "event-stream")]
struct WakePipe {
    receiver: UnixStream,
    waker: Waker,
}

#[cfg(feature = "event-stream")]
impl WakePipe {
    fn new() -> io::Result<Self> {
        let (receiver, sender) = nonblocking_unix_pair()?;
        Ok(WakePipe {
            receiver,
            waker: Waker::new(sender),
        })
    }
}

// I (@zrzka) wasn't able to read more than 1_022 bytes when testing
// reading on macOS/Linux -> we don't need bigger buffer and 1k of bytes
// is enough.
const TTY_BUFFER_SIZE: usize = 1_024;

pub(crate) struct UnixInternalEventSource {
    parser: Parser,
    tty_buffer: [u8; TTY_BUFFER_SIZE],
    tty: FileDesc<'static>,
    winch_signal_receiver: UnixStream,
    #[cfg(feature = "event-stream")]
    wake_pipe: WakePipe,
}

fn nonblocking_unix_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (receiver, sender) = UnixStream::pair()?;
    receiver.set_nonblocking(true)?;
    sender.set_nonblocking(true)?;
    Ok((receiver, sender))
}

impl UnixInternalEventSource {
    pub fn new() -> io::Result<Self> {
        UnixInternalEventSource::from_file_descriptor(tty_fd()?)
    }

    pub(crate) fn from_file_descriptor(input_fd: FileDesc<'static>) -> io::Result<Self> {
        Ok(UnixInternalEventSource {
            parser: Parser::default(),
            tty_buffer: [0u8; TTY_BUFFER_SIZE],
            tty: input_fd,
            winch_signal_receiver: {
                let (receiver, sender) = nonblocking_unix_pair()?;
                // Unregistering is unnecessary because EventSource is a singleton
                pipe::register(rustix::process::Signal::WINCH.as_raw(), sender)?;
                receiver
            },
            #[cfg(feature = "event-stream")]
            wake_pipe: WakePipe::new()?,
        })
    }
}

impl UnixInternalEventSource {
    /// Whether the terminal has gone away, after a read that returned no bytes.
    ///
    /// Only needed on macOS, where `poll` uses `select`, which doesn't report hangups. Ctrl+D also
    /// reads as no bytes when raw mode is off, but only a closed terminal stays readable with
    /// nothing to read.
    fn is_closed(&self) -> io::Result<bool> {
        let mut fds = [pollfd {
            fd: self.tty.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];
        poll(&mut fds, Some(Duration::ZERO)).map_err(io::Error::other)?;
        Ok(fds[0].revents != 0 && !has_unread_input(&self.tty))
    }
}

/// read_complete reads from a non-blocking file descriptor
/// until the buffer is full or it would block.
///
/// Similar to `std::io::Read::read_to_end`, except this function
/// only fills the given buffer and does not read beyond that.
fn read_complete(fd: &FileDesc, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match fd.read(buf) {
            Ok(x) => return Ok(x),
            Err(e) => match e.kind() {
                io::ErrorKind::WouldBlock => return Ok(0),
                io::ErrorKind::Interrupted => continue,
                _ => return Err(e),
            },
        }
    }
}

impl EventSource for UnixInternalEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        let timeout = PollTimeout::new(timeout);

        fn make_pollfd<F: AsRawFd>(fd: &F) -> pollfd {
            pollfd {
                fd: fd.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            }
        }

        #[cfg(not(feature = "event-stream"))]
        let mut fds = [
            make_pollfd(&self.tty),
            make_pollfd(&self.winch_signal_receiver),
        ];

        #[cfg(feature = "event-stream")]
        let mut fds = [
            make_pollfd(&self.tty),
            make_pollfd(&self.winch_signal_receiver),
            make_pollfd(&self.wake_pipe.receiver),
        ];

        // check if there are buffered events from the last read
        if let Some(event) = self.parser.next() {
            return Ok(Some(event));
        }

        loop {
            match poll(&mut fds, self.parser.next_wait(&timeout)) {
                Err(filedescriptor::Error::Poll(e)) | Err(filedescriptor::Error::Io(e)) => {
                    match e.kind() {
                        // retry on EINTR
                        io::ErrorKind::Interrupted => continue,
                        _ => return Err(e),
                    }
                }
                Err(e) => {
                    return Err(std::io::Error::other(format!(
                        "got unexpected error while polling: {e:?}"
                    )));
                }
                Ok(_) => (),
            };
            let hung_up = fds[0].revents & (POLLHUP | POLLERR) != 0;
            if hung_up || fds[0].revents & POLLIN != 0 {
                // Read once, then poll again. The tty can block, so a second read could hang.
                let read_count = match self.tty.read(&mut self.tty_buffer) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
                    Ok(0) if hung_up || (cfg!(target_os = "macos") && self.is_closed()?) => {
                        return Err(input_closed_error());
                    }
                    // Linux can return EIO instead of end of file.
                    Err(_) if hung_up => return Err(input_closed_error()),
                    result => result?,
                };
                self.parser
                    .advance(&self.tty_buffer[..read_count], has_unread_input(&self.tty));

                if let Some(event) = self.parser.next() {
                    return Ok(Some(event));
                }

                // Poll again, even if time is up, until the input runs out or forms an event.
                if read_count > 0 {
                    continue;
                }
            } else {
                self.parser.release_expired();
                if let Some(event) = self.parser.next() {
                    return Ok(Some(event));
                }
            }
            if fds[1].revents & POLLIN != 0 {
                let fd = FileDesc::Borrowed(self.winch_signal_receiver.as_fd());
                // drain the pipe
                while read_complete(&fd, &mut [0; 1024])? != 0 {}
                let new_size = crate::terminal::size()?;
                return Ok(Some(InternalEvent::Event(Event::Resize(
                    new_size.0, new_size.1,
                ))));
            }

            #[cfg(feature = "event-stream")]
            if fds[2].revents & POLLIN != 0 {
                let fd = FileDesc::Borrowed(self.wake_pipe.receiver.as_fd());
                // drain the pipe
                while read_complete(&fd, &mut [0; 1024])? != 0 {}

                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Poll operation was woken up by `Waker::wake`",
                ));
            }

            // Checked after polling, so that a zero timeout still polls once.
            if timeout.elapsed() {
                return Ok(None);
            }
        }
    }

    fn has_unfinished_input(&self) -> bool {
        self.parser.has_unfinished_sequence()
    }

    fn discard_unfinished_input(&mut self) {
        self.parser.discard_unfinished();
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.wake_pipe.waker.clone()
    }
}
