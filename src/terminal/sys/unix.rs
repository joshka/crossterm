//! UNIX related logic for terminal manipulation.

#[cfg(feature = "events")]
use crate::event::KeyboardEnhancementFlags;
use crate::terminal::{WindowSize, sys::file_descriptor::tty_fd};
use parking_lot::Mutex;
use rustix::{
    fd::AsFd,
    stdio::{stderr, stdin, stdout},
    termios::{Termios, Winsize, tcgetwinsize},
};

use std::io;

// Some(Termios) -> we're in the raw mode and this is the previous mode
// None -> we're not in the raw mode
static TERMINAL_MODE_PRIOR_RAW_MODE: Mutex<Option<Termios>> = parking_lot::const_mutex(None);

pub(crate) fn is_raw_mode_enabled() -> bool {
    TERMINAL_MODE_PRIOR_RAW_MODE.lock().is_some()
}

pub(crate) fn size() -> io::Result<(u16, u16)> {
    window_size().map(|size| (size.columns, size.rows))
}

pub(crate) fn window_size() -> io::Result<WindowSize> {
    let mut size = reported_window_size()?;
    // Serial lines and some terminals inside other programs, such as Emacs eshell, don't know their
    // size and report 0x0. The user can set these variables to say what it is.
    if size.columns == 0 && size.rows == 0 {
        size.columns = size_from_env("COLUMNS");
        size.rows = size_from_env("LINES");
    }
    Ok(size)
}

fn reported_window_size() -> io::Result<WindowSize> {
    if let Ok(tty) = tty_fd() {
        if let Ok(size) = tcgetwinsize(&tty) {
            return Ok(size.into());
        }
    }

    tcgetwinsize(stdout())
        .or_else(|_| tcgetwinsize(stderr()))
        .or_else(|_| tcgetwinsize(stdin()))
        .map(WindowSize::from)
        .map_err(io::Error::from)
}

fn size_from_env(name: &str) -> u16 {
    let value = std::env::var(name).ok();
    value.and_then(|value| value.parse().ok()).unwrap_or(0)
}

impl From<Winsize> for WindowSize {
    fn from(size: Winsize) -> WindowSize {
        WindowSize {
            columns: size.ws_col,
            rows: size.ws_row,
            width: size.ws_xpixel,
            height: size.ws_ypixel,
        }
    }
}

pub(crate) fn enable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if original_mode.is_some() {
        return Ok(());
    }

    let tty = tty_fd()?;
    let mut ios = get_terminal_attr(&tty)?;
    let original_mode_ios = ios.clone();
    ios.make_raw();
    set_terminal_attr(&tty, &ios)?;
    // Keep it last - set the original mode only if we were able to switch to the raw mode
    *original_mode = Some(original_mode_ios);
    Ok(())
}

/// Reset the raw mode.
///
/// More precisely, reset the whole termios mode to what it was before the first call
/// to [enable_raw_mode]. If you don't mess with termios outside of crossterm, it's
/// effectively disabling the raw mode and doing nothing else.
pub(crate) fn disable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if let Some(original_mode_ios) = original_mode.as_ref() {
        let tty = tty_fd()?;
        set_terminal_attr(&tty, original_mode_ios)?;
        // Keep it last - remove the original mode only if we were able to switch back
        *original_mode = None;
    }
    Ok(())
}

fn get_terminal_attr(fd: impl AsFd) -> io::Result<Termios> {
    let result = rustix::termios::tcgetattr(fd)?;
    Ok(result)
}

fn set_terminal_attr(fd: impl AsFd, termios: &Termios) -> io::Result<()> {
    rustix::termios::tcsetattr(fd, rustix::termios::OptionalActions::Now, termios)?;
    Ok(())
}

/// Queries the terminal's support for progressive keyboard enhancement.
///
/// On unix systems, this function will block and possibly time out while
/// [`crossterm::event::read`](crate::event::read) or [`crossterm::event::poll`](crate::event::poll)
/// are being called.
#[cfg(feature = "events")]
pub fn supports_keyboard_enhancement() -> io::Result<bool> {
    query_keyboard_enhancement_flags().map(|flags| flags.is_some())
}

/// Queries the terminal's currently active keyboard enhancement flags.
///
/// On unix systems, this function will block and possibly time out while
/// [`crossterm::event::read`](crate::event::read) or [`crossterm::event::poll`](crate::event::poll)
/// are being called.
#[cfg(feature = "events")]
pub fn query_keyboard_enhancement_flags() -> io::Result<Option<KeyboardEnhancementFlags>> {
    if is_raw_mode_enabled() {
        query_keyboard_enhancement_flags_raw()
    } else {
        query_keyboard_enhancement_flags_nonraw()
    }
}

#[cfg(feature = "events")]
fn query_keyboard_enhancement_flags_nonraw() -> io::Result<Option<KeyboardEnhancementFlags>> {
    enable_raw_mode()?;
    let flags = query_keyboard_enhancement_flags_raw();
    disable_raw_mode()?;
    flags
}

#[cfg(feature = "events")]
fn query_keyboard_enhancement_flags_raw() -> io::Result<Option<KeyboardEnhancementFlags>> {
    use crate::event::{
        filter::KeyboardEnhancementFlagsFilter,
        internal::{self, InternalEvent},
    };
    use crate::terminal::sys::file_descriptor::write_query;
    use std::time::Duration;

    // This is the recommended method for testing support for the keyboard enhancement protocol.
    // We send a query for the flags supported by the terminal and then the primary device
    // attributes query. If we receive the primary device attributes response but not the
    // keyboard enhancement flags, none of the flags are supported.
    //
    // See <https://sw.kovidgoyal.net/kitty/keyboard-protocol/#detection-of-support-for-this-protocol>

    // ESC [ ? u        Query progressive keyboard enhancement flags (kitty protocol).
    // ESC [ c          Query primary device attributes.
    const QUERY: &[u8] = b"\x1B[?u\x1B[c";

    // Discard replies to earlier queries. This also fails if the terminal is closed, when opening
    // /dev/tty would block forever on macOS.
    while internal::poll(Some(Duration::ZERO), &KeyboardEnhancementFlagsFilter)? {
        internal::read(&KeyboardEnhancementFlagsFilter)?;
    }

    write_query(QUERY)?;

    if !internal::poll(
        Some(Duration::from_millis(2000)),
        &KeyboardEnhancementFlagsFilter,
    )? {
        return Err(io::Error::other(
            "The keyboard enhancement status could not be read within a normal duration",
        ));
    }

    match internal::read(&KeyboardEnhancementFlagsFilter) {
        Ok(InternalEvent::KeyboardEnhancementFlags(current_flags)) => {
            // Flush DA1 if the terminal sent it. Do not block forever when it did not.
            flush_primary_device_attributes(Duration::from_millis(2000));
            Ok(Some(current_flags))
        }
        _ => Ok(None),
    }
}

/// Drain a Primary Device Attributes reply if it is already queued or arrives soon.
///
/// `internal::read` waits indefinitely, so a terminal that answers `CSI ? u` but never
/// answers `CSI c` would hang here. Bound the wait to the same timeout as the flags probe.
#[cfg(feature = "events")]
fn flush_primary_device_attributes(timeout: std::time::Duration) {
    use crate::event::{filter::PrimaryDeviceAttributesFilter, internal};

    if let Ok(true) = internal::poll(Some(timeout), &PrimaryDeviceAttributesFilter) {
        let _ = internal::read(&PrimaryDeviceAttributesFilter);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        ffi::OsStr,
        fs::File,
        os::unix::{ffi::OsStrExt, process::CommandExt},
        path::Path,
        process::{Command, Stdio},
    };

    use rustix::{
        process::setsid,
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::{Winsize, tcgetwinsize, tcsetwinsize},
    };

    // Test size lookup through /dev/tty, stdout, stderr, and stdin using private PTYs, without
    // requiring an interactive terminal. Each parent configures a subprocess that runs an ignored
    // assertion test. The standard-descriptor cases share the same child test; controlling-terminal
    // setup and the error case have their own children. Subprocesses isolate descriptor and session
    // changes from the other tests.
    //
    // The parent collects child failures through the test harness's stdout, except when stdout is
    // the terminal under test: that case uses --nocapture and collects stderr. Each child prints a
    // completion marker after its assertions. The parent checks it because an incorrect --exact
    // test name can run zero tests and still exit successfully.

    /// Verify /dev/tty lookup by giving the child a private controlling terminal while redirecting
    /// all standard descriptors.
    #[test]
    fn size_uses_controlling_terminal() {
        let (pty, _terminal) = terminal_with_size();
        let test_name = "terminal::sys::unix::tests::check_controlling_terminal_size";
        let mut child = child_test(test_name);
        // Pass the endpoint path to the child so it can acquire a controlling terminal after exec.
        // Every standard descriptor is redirected, requiring /dev/tty.
        let name = ptsname(&pty, Vec::new()).unwrap();
        let terminal_path = OsStr::from_bytes(name.to_bytes());
        child
            .arg("--show-output")
            .env("CROSSTERM_TEST_TERMINAL_PATH", terminal_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Acquire the parent-provided terminal and check cell and pixel dimensions through both public
    /// APIs. Runs only in the isolated child.
    #[test]
    #[ignore = "launched by size_uses_controlling_terminal with isolated descriptors"]
    fn check_controlling_terminal_size() {
        assert_no_controlling_terminal();

        // Explicitly acquire this endpoint as the child's controlling terminal rather than relying
        // on platform-specific open behavior. Close the setup handle so the API must reopen the
        // terminal through /dev/tty.
        let terminal_path = std::env::var_os("CROSSTERM_TEST_TERMINAL_PATH").unwrap();
        let terminal = File::options()
            .read(true)
            .write(true)
            .open(terminal_path)
            .unwrap();
        rustix::process::ioctl_tiocsctty(&terminal).unwrap();
        drop(terminal);

        assert!(
            File::open("/dev/tty").is_ok(),
            "check the controlling terminal setup"
        );
        assert_eq!(crate::terminal::size().unwrap(), (81, 23));
        let window = crate::terminal::window_size().unwrap();
        assert_eq!((window.columns, window.rows), (81, 23));
        let pixel_size = (window.width, window.height);
        assert_eq!(pixel_size, (810, 460), "preserve pixel dimensions");

        println!("terminal size checked");
    }

    /// Verify that stdin's terminal wins over a different controlling terminal, because input, raw
    /// mode and queries use it too.
    #[test]
    fn size_prefers_the_input_terminal() {
        let (input_pty, input) = terminal_with_size();
        let (controlling_pty, controlling) = terminal_with_size();
        let mut size = tcgetwinsize(&controlling).unwrap();
        size.ws_col = 50;
        tcsetwinsize(&controlling, size).unwrap();
        let mut child = child_test("terminal::sys::unix::tests::check_input_terminal_size");
        let name = ptsname(&controlling_pty, Vec::new()).unwrap();
        let terminal_path = OsStr::from_bytes(name.to_bytes());
        child
            .arg("--show-output")
            .env("CROSSTERM_TEST_TERMINAL_PATH", terminal_path)
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop((input_pty, controlling_pty));

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Runs only in the isolated child.
    #[test]
    #[ignore = "launched by size_prefers_the_input_terminal with two private terminals"]
    fn check_input_terminal_size() {
        assert_no_controlling_terminal();
        let path = std::env::var_os("CROSSTERM_TEST_TERMINAL_PATH").unwrap();
        let terminal = File::options().read(true).write(true).open(path).unwrap();
        rustix::process::ioctl_tiocsctty(&terminal).unwrap();

        let controlling = tcgetwinsize(File::open("/dev/tty").unwrap()).unwrap();
        assert_eq!(controlling.ws_col, 50);
        assert_eq!(crate::terminal::size().unwrap(), (81, 23));

        println!("terminal size checked");
    }

    /// Verify that COLUMNS and LINES are used if the terminal reports a size of 0x0, as serial lines
    /// do.
    #[test]
    fn size_uses_environment_when_the_terminal_reports_zero() {
        let (pty, terminal) = terminal_with_size();
        let mut size = tcgetwinsize(&terminal).unwrap();
        (size.ws_col, size.ws_row) = (0, 0);
        tcsetwinsize(&terminal, size).unwrap();
        let mut child = child_test("terminal::sys::unix::tests::check_size_from_environment");
        child
            .arg("--show-output")
            .env("COLUMNS", "100")
            .env("LINES", "40")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Runs only in the isolated child.
    #[test]
    #[ignore = "launched by size_uses_environment_when_the_terminal_reports_zero"]
    fn check_size_from_environment() {
        assert_eq!(crate::terminal::size().unwrap(), (100, 40));

        println!("terminal size checked");
    }

    /// Verify stdout lookup with a PTY on stdout and no controlling terminal. Capture child
    /// diagnostics on stderr so stdout remains the terminal under test.
    #[test]
    fn size_uses_stdout_terminal() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "terminal::sys::unix::tests::check_terminal_size";
        let mut child = child_test(test_name);
        child
            .arg("--nocapture")
            .stdin(Stdio::null())
            .stdout(Stdio::from(terminal))
            .stderr(Stdio::piped());
        // stdout must be the only usable terminal, so detach /dev/tty.
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Verify stderr fallback with stdout piped, stdin disconnected, and /dev/tty unavailable. The
    /// shared child checks the private PTY dimensions.
    #[test]
    fn size_uses_stderr_when_stdout_is_redirected() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "terminal::sys::unix::tests::check_terminal_size";
        let mut child = child_test(test_name);
        child
            .arg("--show-output")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(terminal));
        // Detach /dev/tty so the query must use the configured standard descriptor. Inheriting an
        // already-open endpoint does not acquire a controlling terminal.
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Verify stdin fallback with stdout and stderr redirected and /dev/tty unavailable. The shared
    /// child checks the private PTY dimensions.
    #[test]
    fn size_uses_stdin_when_stdout_and_stderr_are_redirected() {
        let (pty, terminal) = terminal_with_size();
        let test_name = "terminal::sys::unix::tests::check_terminal_size";
        let mut child = child_test(test_name);
        child
            .arg("--show-output")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Detach /dev/tty so the query must use the configured standard descriptor. Inheriting an
        // already-open endpoint does not acquire a controlling terminal.
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();
        drop(pty);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Check both public APIs against the configured cell and pixel dimensions. The stdout, stderr,
    /// and stdin parents each supply a single usable terminal.
    #[test]
    #[ignore = "launched by the stdout, stderr, and stdin tests with isolated descriptors"]
    fn check_terminal_size() {
        assert_no_controlling_terminal();

        assert_eq!(crate::terminal::size().unwrap(), (81, 23));
        let window = crate::terminal::window_size().unwrap();
        assert_eq!((window.columns, window.rows), (81, 23));
        let pixel_size = (window.width, window.height);
        assert_eq!(pixel_size, (810, 460), "preserve pixel dimensions");

        // The stdout scenario captures stderr with --nocapture; the other scenarios capture the
        // harness output on stdout. Emit the marker on both streams.
        println!("terminal size checked");
        eprintln!("terminal size checked");
    }

    /// Verify failure when the child has no controlling terminal and all standard descriptors are
    /// connected to pipes or /dev/null.
    #[test]
    fn size_returns_error_without_a_terminal() {
        let test_name = "terminal::sys::unix::tests::check_no_terminal_size";
        let mut child = child_test(test_name);
        child
            .arg("--show-output")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Detach /dev/tty so no terminal remains available to the child.
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("terminal size checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// The keyboard enhancement query must surface a persistent input-reader
    /// error instead of retrying forever (issue #1175).
    #[test]
    #[cfg(feature = "events")]
    fn keyboard_enhancement_query_returns_error_without_a_terminal() {
        let test_name =
            "terminal::sys::unix::tests::check_keyboard_enhancement_query_without_terminal";
        let mut child = child_test(test_name);
        child
            .arg("--show-output")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Detach /dev/tty so the input reader has no terminal to poll.
        detach_controlling_terminal(&mut child);

        let output = child.output().unwrap();

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("keyboard enhancement query checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Check that the keyboard enhancement query returns an error instead of
    /// looping forever when the input reader cannot be initialized. Runs only
    /// in the child with no usable terminal.
    #[test]
    #[ignore = "launched by keyboard_enhancement_query_returns_error_without_a_terminal with isolated descriptors"]
    #[cfg(feature = "events")]
    fn check_keyboard_enhancement_query_without_terminal() {
        assert_no_controlling_terminal();

        // Run the query on a thread so a regression (retrying forever) fails
        // by timeout instead of hanging the child.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(super::query_keyboard_enhancement_flags_raw());
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("query did not return within 5s, it is retrying forever");
        assert!(
            result.is_err(),
            "query must fail without a terminal, got {result:?}"
        );

        println!("keyboard enhancement query checked");
    }

    /// Check that both public APIs fail and size returns the final descriptor error. Runs only in
    /// the child with no usable terminal.
    #[test]
    #[ignore = "launched by size_returns_error_without_a_terminal with isolated descriptors"]
    fn check_no_terminal_size() {
        assert_no_controlling_terminal();

        // The errno for /dev/null varies by OS; compare with the final query directly.
        let expected = rustix::termios::tcgetwinsize(rustix::stdio::stdin()).unwrap_err();
        let error = crate::terminal::size().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(expected.raw_os_error()));
        assert!(crate::terminal::window_size().is_err());

        println!("terminal size checked");
    }

    /// Verify that the keyboard enhancement query returns when the terminal answers `CSI ? u` but
    /// never answers `CSI c`. The child has no /dev/tty, so it uses the terminal on stdin.
    #[test]
    #[cfg(feature = "events")]
    fn keyboard_enhancement_query_returns_without_da1() {
        use std::io::{Read, Write};

        let (pty, terminal) = terminal_with_size();
        let test_name = "terminal::sys::unix::tests::check_keyboard_enhancement_query_without_da1";
        let mut child = child_test(test_name);
        child
            .arg("--nocapture")
            .stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_controlling_terminal(&mut child);
        let child = child.spawn().unwrap();

        let mut master = File::from(pty);
        let mut received = Vec::new();
        while !received.ends_with(b"\x1B[?u\x1B[c") {
            let mut byte = [0];
            master.read_exact(&mut byte).unwrap();
            received.push(byte[0]);
        }
        master.write_all(b"\x1B[?0u").unwrap();
        let output = child.wait_with_output().unwrap();
        drop(master);

        let diagnostics = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{diagnostics}");
        let child_ran = diagnostics.contains("keyboard enhancement query checked");
        assert!(child_ran, "missing completion marker:\n{diagnostics}");
    }

    /// Run the query on a thread, so that a query that never returns fails the test instead of
    /// hanging it. Runs only in the isolated child.
    #[test]
    #[cfg(feature = "events")]
    #[ignore = "launched by keyboard_enhancement_query_returns_without_da1 with a private terminal"]
    fn check_keyboard_enhancement_query_without_da1() {
        assert_no_controlling_terminal();

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(crate::terminal::supports_keyboard_enhancement()));
        let supported = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the query must not wait for DA1 forever");
        assert!(supported.unwrap());

        println!("keyboard enhancement query checked");
    }

    // Launch only the named assertion test in this same binary. It is ignored during normal runs
    // because its parent must configure the child descriptors and session.
    pub(crate) fn child_test(test_name: &str) -> Command {
        let executable = std::env::current_exe().unwrap();
        let mut child = Command::new(executable);
        child.args(["--ignored", "--exact", test_name]);
        child
    }

    // Verify that setsid detached the child from any controlling terminal. Otherwise /dev/tty could
    // satisfy the size query and hide a broken standard-descriptor fallback. A failure here
    // indicates subprocess setup failure, before testing size lookup.
    pub(crate) fn assert_no_controlling_terminal() {
        let tty = File::open("/dev/tty");
        assert!(tty.is_err(), "setsid must detach the controlling terminal");
    }

    // Configure a pre-exec hook that starts the child in a new session without a controlling
    // terminal. The parent session stays unchanged. The /dev/tty test explicitly acquires its
    // private terminal in the child after exec.
    pub(crate) fn detach_controlling_terminal(child: &mut Command) {
        // SAFETY: The pre_exec hook only calls async-signal-safe setsid.
        unsafe {
            child.pre_exec(|| setsid().map(|_| ()).map_err(std::io::Error::from));
        }
    }

    // Create a private terminal with known cell and pixel dimensions. The parent must keep the PTY
    // open until the child exits. Opening the endpoint here lets descriptor tests inherit it
    // without opening a terminal device in the child's new session.
    pub(crate) fn terminal_with_size() -> (rustix::fd::OwnedFd, File) {
        let pty = openpt(OpenptFlags::RDWR).unwrap();
        grantpt(&pty).unwrap();
        unlockpt(&pty).unwrap();
        let name = ptsname(&pty, Vec::new()).unwrap();
        let path = Path::new(OsStr::from_bytes(name.to_bytes()));
        let terminal = File::options().read(true).write(true).open(path).unwrap();
        let size = Winsize {
            ws_col: 81,
            ws_row: 23,
            ws_xpixel: 810,
            ws_ypixel: 460,
        };
        tcsetwinsize(&terminal, size).unwrap();
        (pty, terminal)
    }
}
