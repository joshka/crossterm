use std::io;

use rustix::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

/// A file descriptor wrapper.
///
/// It allows to retrieve raw file descriptor, write to the file descriptor and
/// mainly it closes the file descriptor once dropped.
pub enum FileDesc<'a> {
    Owned(OwnedFd),
    Borrowed(BorrowedFd<'a>),
}

impl FileDesc<'_> {
    #[cfg(feature = "events")]
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let fd = match self {
            FileDesc::Owned(fd) => fd.as_fd(),
            FileDesc::Borrowed(fd) => fd.as_fd(),
        };
        let result = rustix::io::read(fd, buffer)?;
        Ok(result)
    }

    pub fn raw_fd(&self) -> RawFd {
        match self {
            FileDesc::Owned(fd) => fd.as_raw_fd(),
            FileDesc::Borrowed(fd) => fd.as_raw_fd(),
        }
    }
}

impl AsRawFd for FileDesc<'_> {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

impl AsFd for FileDesc<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            FileDesc::Owned(fd) => fd.as_fd(),
            FileDesc::Borrowed(fd) => fd.as_fd(),
        }
    }
}

/// Opens the terminal crossterm uses: standard input if it's a terminal, otherwise `/dev/tty`.
///
/// Input, raw mode, queries and the window size all use this terminal, so that a query is answered
/// on the terminal it was sent to. The app's own output is the only thing that goes to stdout.
pub fn tty_fd() -> io::Result<FileDesc<'static>> {
    use std::fs::File;

    let stdin = rustix::stdio::stdin();
    let fd = if rustix::termios::isatty(stdin) {
        FileDesc::Borrowed(stdin)
    } else {
        let dev_tty = File::options().read(true).write(true).open("/dev/tty")?;
        FileDesc::Owned(dev_tty.into())
    };
    Ok(fd)
}

/// Writes a query to the terminal that input is read from, where its reply will arrive.
///
/// It is never written to a pipe or a file: that would corrupt the app's output, and nothing would
/// answer.
#[cfg(feature = "events")]
pub(crate) fn write_query(query: &[u8]) -> io::Result<()> {
    use std::{ffi::OsStr, fs::File, io::Write, os::unix::ffi::OsStrExt};

    // The query must follow what the app has already printed. A failure here is about the app's
    // output, not the query.
    let _ = io::stdout().flush();

    let tty = tty_fd()?;
    match write_all(&tty, query) {
        // Standard input can be opened only for reading, as in `app < /dev/tty`.
        Err(rustix::io::Errno::BADF) => {
            let name = rustix::termios::ttyname(&tty, Vec::new())?;
            let path = OsStr::from_bytes(name.to_bytes());
            File::options().write(true).open(path)?.write_all(query)
        }
        result => Ok(result?),
    }
}

#[cfg(feature = "events")]
fn write_all(fd: impl AsFd, mut bytes: &[u8]) -> rustix::io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(&fd, bytes) {
            Ok(written) => bytes = &bytes[written..],
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
