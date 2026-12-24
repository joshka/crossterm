use std::{
    io::{self, Error, Write},
    time::Duration,
};

use crate::{
    event::EscapeSequence,
    query::{Query, QueryBatch, unix::InputTerminal},
};

/// Returns the cursor position (column, row).
///
/// The top left cell is represented as `(0, 0)`.
///
/// The `ESC [ 6 n` query is written to the terminal that input is read from, even if stdout is
/// redirected. Use [`position_to`] to write it elsewhere.
///
/// Fails after two seconds without a reply. Other threads can wait for events at the same time.
///
/// Returns an error if the terminal input reaches end of file.
pub fn position() -> io::Result<(u16, u16)> {
    position_to(&mut InputTerminal)
}

/// Returns the cursor position (column, row) after writing the position query to `out`.
///
/// The top left cell is represented as `(0, 0)`.
///
/// The `ESC [ 6 n` query is written to and flushed on `out`; the reply is read from the same
/// input source as [`position`], with the same raw mode handling and two second timeout. Use
/// this to send the query along with buffered output, or through a connection that forwards it to
/// the terminal.
///
/// Fails after two seconds without a reply. Other threads can wait for events at the same time.
pub fn position_to(out: &mut dyn Write) -> io::Result<(u16, u16)> {
    let mut batch = QueryBatch::new(Duration::from_secs(2));
    let position = batch.add(CursorPosition);
    batch.execute_to(out)?.take(position).ok_or_else(|| {
        Error::other("The cursor position could not be read within a normal duration")
    })
}

/// Device status report 6, `ESC [ 6 n`. The reply is `ESC [ row ; column R`, counted from 1.
struct CursorPosition;

impl Query for CursorPosition {
    type Reply = (u16, u16);

    fn request(&self) -> Vec<u8> {
        b"\x1B[6n".to_vec()
    }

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

#[cfg(test)]
mod tests {
    use std::{
        fs::File,
        io::{BufWriter, Read},
        process::Stdio,
    };

    use super::*;
    use crate::terminal::{
        enable_raw_mode,
        sys::{
            is_raw_mode_enabled,
            unix::tests::{
                assert_no_controlling_terminal, child_test, detach_controlling_terminal,
                terminal_with_size,
            },
        },
    };

    // Each parent runs an ignored test in a child process with a private PTY on stdin and no
    // /dev/tty, so the reply can only come from that PTY. The parent plays the terminal: it waits
    // for the query on a pipe, then writes the reply to the PTY. Each child prints a completion
    // marker, because an incorrect --exact test name can run zero tests and still exit successfully.

    const QUERY: &[u8] = b"\x1B[6n";
    // CSI row ; column R is 1-based, so this is position (40, 21).
    const REPLY: &[u8] = b"\x1B[22;41R";

    /// Verify that `position()` writes its query to the terminal on stdin, not to the stdout pipe.
    #[test]
    fn position_writes_query_to_the_input_terminal() {
        let (pty, terminal) = terminal_with_size();
        let mut command =
            child_test("cursor::sys::unix::tests::check_position_with_redirected_stdout");
        command
            .arg("--nocapture")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut command);
        let child = command.spawn().unwrap();
        // Close our copy of the child's terminal, so that reading fails if the child exits early.
        drop(command);

        let mut master = File::from(pty);
        let mut received = Vec::new();
        while !received.ends_with(QUERY) {
            let mut byte = [0];
            master.read_exact(&mut byte).unwrap();
            received.push(byte[0]);
        }
        master.write_all(REPLY).unwrap();
        let output = child.wait_with_output().unwrap();
        drop(master);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        assert!(!diagnostics.contains("\x1B[6n"), "{diagnostics:?}");
        let child_ran = diagnostics.contains("position checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Runs only in the isolated child.
    #[test]
    #[ignore = "launched by position_writes_query_to_the_input_terminal"]
    fn check_position_with_redirected_stdout() {
        assert_no_controlling_terminal();

        assert!(!is_raw_mode_enabled());
        assert_eq!(position().unwrap(), (40, 21));
        assert!(!is_raw_mode_enabled());

        println!("position checked");
    }

    /// Verify that `position_to` writes the query to the chosen writer, here stderr, and not to
    /// stdout. The child buffers stderr, so the query only arrives if `position_to` flushes it.
    #[test]
    fn position_to_writes_query_to_chosen_writer() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "cursor::sys::unix::tests::check_position_to_writes_to_chosen_writer";
        let mut command = child_test(test_name);
        command
            .arg("--nocapture")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        detach_controlling_terminal(&mut command);
        let mut child = command.spawn().unwrap();

        let mut stderr = child.stderr.take().unwrap();
        let mut errors = Vec::new();
        while !errors.ends_with(QUERY) {
            let mut byte = [0];
            stderr.read_exact(&mut byte).unwrap();
            errors.push(byte[0]);
        }
        let mut master = File::from(pty);
        master.write_all(REPLY).unwrap();
        stderr.read_to_end(&mut errors).unwrap();
        let output = child.wait_with_output().unwrap();
        drop(master);

        let errors = String::from_utf8_lossy(&errors);
        assert_eq!(output.status.code(), Some(0), "{errors}");
        let diagnostics = String::from_utf8_lossy(&output.stdout);
        let child_ran = diagnostics.contains("position_to checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
        let query_on_stdout = diagnostics.contains("\x1B[6n");
        assert!(!query_on_stdout, "unexpected query:\n{diagnostics:?}");
    }

    /// Raw mode is off before the call, and must be off again afterwards. Runs only in the isolated
    /// child.
    #[test]
    #[ignore = "launched by position_to_writes_query_to_chosen_writer"]
    fn check_position_to_writes_to_chosen_writer() {
        assert_no_controlling_terminal();
        let mut writer = BufWriter::new(io::stderr());

        let position = position_to(&mut writer).unwrap();

        assert_eq!(position, (40, 21));
        assert!(!is_raw_mode_enabled());
        println!("position_to checked");
    }

    /// Verify that `position_to` leaves raw mode on if it was already on.
    #[test]
    fn position_to_keeps_raw_mode_enabled() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "cursor::sys::unix::tests::check_position_to_keeps_raw_mode_enabled";
        let mut command = child_test(test_name);
        command
            .arg("--nocapture")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        detach_controlling_terminal(&mut command);
        let mut child = command.spawn().unwrap();

        let mut stderr = child.stderr.take().unwrap();
        let mut errors = Vec::new();
        while !errors.ends_with(QUERY) {
            let mut byte = [0];
            stderr.read_exact(&mut byte).unwrap();
            errors.push(byte[0]);
        }
        let mut master = File::from(pty);
        master.write_all(REPLY).unwrap();
        stderr.read_to_end(&mut errors).unwrap();
        let output = child.wait_with_output().unwrap();
        drop(master);

        let errors = String::from_utf8_lossy(&errors);
        assert_eq!(output.status.code(), Some(0), "{errors}");
        let diagnostics = String::from_utf8_lossy(&output.stdout);
        let child_ran = diagnostics.contains("raw mode checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Runs only in the isolated child.
    #[test]
    #[ignore = "launched by position_to_keeps_raw_mode_enabled"]
    fn check_position_to_keeps_raw_mode_enabled() {
        assert_no_controlling_terminal();
        enable_raw_mode().unwrap();

        let position = position_to(&mut io::stderr()).unwrap();

        assert_eq!(position, (40, 21));
        assert!(is_raw_mode_enabled());
        println!("raw mode checked");
    }

    /// Verify that `position_to` returns a writer error and restores raw mode. The query is never
    /// sent, so the parent has nothing to answer.
    #[test]
    fn position_to_returns_writer_error() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "cursor::sys::unix::tests::check_position_to_returns_writer_error";
        let mut command = child_test(test_name);
        command
            .arg("--show-output")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut command);

        let output = command.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("writer error checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Runs only in the isolated child.
    #[test]
    #[ignore = "launched by position_to_returns_writer_error"]
    fn check_position_to_returns_writer_error() {
        assert_no_controlling_terminal();
        // An empty buffer has no room for the query.
        let mut writer: &mut [u8] = &mut [];

        let error = position_to(&mut writer).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert!(!is_raw_mode_enabled());
        println!("writer error checked");
    }
}
