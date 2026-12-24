//! This is a WINDOWS specific implementation for input related action.

use std::convert::TryFrom;
use std::io;
#[cfg(feature = "bracketed-paste")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};

use crossterm_winapi::{ConsoleMode, Handle};

pub(crate) mod key_report;
pub(crate) mod parse;
pub(crate) mod poll;
#[cfg(feature = "event-stream")]
pub(crate) mod waker;

/// Reports the mouse as input records.
const ENABLE_MOUSE_INPUT: u32 = 0x0010;
/// Reports window size changes as input records.
const ENABLE_WINDOW_INPUT: u32 = 0x0008;
/// Lets the user select and paste with the mouse, so the console keeps clicks to itself.
const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
/// Without this flag, `SetConsoleMode` ignores [`ENABLE_QUICK_EDIT_MODE`].
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;

/// The flags that mouse capture changes. Raw mode and other features own the rest.
const MOUSE_CAPTURE_FLAGS: u32 =
    ENABLE_MOUSE_INPUT | ENABLE_WINDOW_INPUT | ENABLE_QUICK_EDIT_MODE | ENABLE_EXTENDED_FLAGS;

/// Returns the console mode with mouse capture on.
fn mouse_capture_mode(current: u32) -> u32 {
    let without_quick_edit = current & !ENABLE_QUICK_EDIT_MODE;
    without_quick_edit | ENABLE_MOUSE_INPUT | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS
}

/// Returns the console mode with the mouse capture flags put back as they were in `original`.
fn restored_mode(current: u32, original: u32) -> u32 {
    (current & !MOUSE_CAPTURE_FLAGS) | (original & MOUSE_CAPTURE_FLAGS)
}

/// The console input mode from before mouse capture was enabled.
///
/// This is `u64::MAX` when mouse capture is off, or a `u32` console mode when it's on.
static MODE_BEFORE_CAPTURE: AtomicU64 = AtomicU64::new(CAPTURE_OFF);
const CAPTURE_OFF: u64 = u64::MAX;

pub(crate) fn enable_mouse_capture() -> io::Result<()> {
    let console = ConsoleMode::from(Handle::current_in_handle()?);
    let current = console.mode()?;
    console.set_mode(mouse_capture_mode(current))?;
    // Enabling twice keeps the mode from before the first time.
    let _ = MODE_BEFORE_CAPTURE.compare_exchange(
        CAPTURE_OFF,
        u64::from(current),
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    Ok(())
}

/// Does nothing if mouse capture is off.
pub(crate) fn disable_mouse_capture() -> io::Result<()> {
    let Ok(original) = u32::try_from(MODE_BEFORE_CAPTURE.load(Ordering::Acquire)) else {
        return Ok(());
    };
    let console = ConsoleMode::from(Handle::current_in_handle()?);
    console.set_mode(restored_mode(console.mode()?, original))?;
    MODE_BEFORE_CAPTURE.store(CAPTURE_OFF, Ordering::Release);
    Ok(())
}

/// Makes the console send keys, mouse events and pastes as escape sequences.
pub(crate) const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

/// Whether crossterm turned on VT input for bracketed paste, and so must turn it off again.
#[cfg(feature = "bracketed-paste")]
static PASTE_ENABLED_VT_INPUT: AtomicBool = AtomicBool::new(false);

/// Turns on VT input, which the console needs before it can mark the start and end of a paste.
///
/// Without a console (Git Bash and mintty) or on one without VT input, the mode is left alone and
/// the caller still asks the terminal for bracketed paste.
#[cfg(feature = "bracketed-paste")]
pub(crate) fn enable_bracketed_paste() -> io::Result<()> {
    let console = match Handle::current_in_handle() {
        Ok(handle) => ConsoleMode::from(handle),
        Err(error) if is_no_console(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let current = match console.mode() {
        Ok(mode) => mode,
        Err(error) if is_no_console(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let in_windows_terminal = std::env::var_os("WT_SESSION").is_some();
    if !console_marks_pastes(windows_build(), in_windows_terminal) {
        return Ok(());
    }
    if current & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
        // Already on, either from an earlier call or because the parent process uses it.
        return Ok(());
    }
    match console.set_mode(current | ENABLE_VIRTUAL_TERMINAL_INPUT) {
        Ok(()) => PASTE_ENABLED_VT_INPUT.store(true, Ordering::Release),
        // The console applies the flags it knows even when it rejects one, so put them back.
        Err(error) if is_unknown_flag(&error) => console.set_mode(current)?,
        Err(error) => return Err(error),
    }
    Ok(())
}

/// Whether VT input is worth turning on for pastes.
///
/// The console window of Windows 10 neither marks pastes nor sends key reports, so VT input would
/// only make Shift+Enter arrive as Enter there. Windows Terminal brings its own console, which does
/// both on any version of Windows.
#[cfg(feature = "bracketed-paste")]
fn console_marks_pastes(windows_build: u32, in_windows_terminal: bool) -> bool {
    /// Windows Server 2022, the first version whose console sends key reports.
    const FIRST_BUILD_WITH_KEY_REPORTS: u32 = 20348;
    in_windows_terminal || windows_build >= FIRST_BUILD_WITH_KEY_REPORTS
}

/// Returns the build number of Windows. `GetVersionEx` reports an older one to most programs.
#[cfg(feature = "bracketed-paste")]
fn windows_build() -> u32 {
    use winapi::um::winnt::OSVERSIONINFOW;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(version: *mut OSVERSIONINFOW) -> i32;
    }

    // SAFETY: OSVERSIONINFOW is plain data, so all zero bytes is a valid value.
    let mut version: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    version.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: `version` is valid for writes and holds its own size. The call always succeeds.
    unsafe { RtlGetVersion(&mut version) };
    version.dwBuildNumber
}

/// Whether to ask the console for key reports, which carry what VT input loses: key releases and
/// modifiers such as those of Shift+Enter. See [`key_report`].
///
/// If VT input was on already, whoever turned it on also decides about key reports. Turning them
/// off again could take them away from the parent process.
#[cfg(feature = "bracketed-paste")]
pub(crate) fn wants_key_reports() -> bool {
    PASTE_ENABLED_VT_INPUT.load(Ordering::Acquire)
}

/// Turns VT input off again if [`enable_bracketed_paste`] turned it on.
#[cfg(feature = "bracketed-paste")]
pub(crate) fn disable_bracketed_paste() -> io::Result<()> {
    if !PASTE_ENABLED_VT_INPUT.load(Ordering::Acquire) {
        return Ok(());
    }
    let console = ConsoleMode::from(Handle::current_in_handle()?);
    console.set_mode(console.mode()? & !ENABLE_VIRTUAL_TERMINAL_INPUT)?;
    PASTE_ENABLED_VT_INPUT.store(false, Ordering::Release);
    Ok(())
}

#[cfg(feature = "bracketed-paste")]
fn is_no_console(error: &io::Error) -> bool {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_INVALID_HANDLE: i32 = 6;
    matches!(
        error.raw_os_error(),
        Some(ERROR_FILE_NOT_FOUND | ERROR_INVALID_HANDLE)
    )
}

#[cfg(feature = "bracketed-paste")]
fn is_unknown_flag(error: &io::Error) -> bool {
    const ERROR_INVALID_PARAMETER: i32 = 87;
    error.raw_os_error() == Some(ERROR_INVALID_PARAMETER)
}

#[cfg(test)]
mod tests {
    use crossterm_winapi::{ConsoleMode, Handle};
    use serial_test::serial;

    use super::*;
    use crate::terminal::{disable_raw_mode, enable_raw_mode};

    /// What cmd.exe and PowerShell leave set for the programs they start.
    const SHELL_MODE: u32 = 0x01f7;
    /// The flags raw mode clears: line input, echo and processed input.
    const COOKED_FLAGS: u32 = 0x0007;

    #[test]
    fn capture_turns_quick_edit_off() {
        assert_eq!(mouse_capture_mode(SHELL_MODE), 0x01bf);
    }

    #[test]
    fn restoring_keeps_raw_mode_changes_made_during_capture() {
        let raw = SHELL_MODE & !COOKED_FLAGS;
        let captured = mouse_capture_mode(raw);
        let cooked_again = captured | COOKED_FLAGS;
        assert_eq!(restored_mode(cooked_again, raw), SHELL_MODE);
    }

    #[test]
    #[serial]
    fn mouse_capture_and_raw_mode_restore_the_console_in_either_order() {
        let console = ConsoleMode::from(Handle::current_in_handle().unwrap());
        let before = console.mode().unwrap();
        console.set_mode(SHELL_MODE).unwrap();

        enable_raw_mode().unwrap();
        enable_mouse_capture().unwrap();
        let captured = console.mode().unwrap();
        disable_raw_mode().unwrap();
        disable_mouse_capture().unwrap();
        let restored = console.mode().unwrap();
        // Disabling again must not change anything.
        disable_mouse_capture().unwrap();
        let restored_again = console.mode().unwrap();

        console.set_mode(before).unwrap();
        assert_eq!(captured, 0x01b8);
        assert_eq!(restored, SHELL_MODE);
        assert_eq!(restored_again, SHELL_MODE);
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn only_the_windows_10_console_does_not_mark_pastes() {
        const WINDOWS_10: u32 = 19045;
        const WINDOWS_11: u32 = 22000;
        assert!(!console_marks_pastes(WINDOWS_10, false));
        assert!(console_marks_pastes(WINDOWS_10, true));
        assert!(console_marks_pastes(WINDOWS_11, false));
        assert!(windows_build() >= 10240);
    }

    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn bracketed_paste_restores_the_console_around_raw_mode_and_mouse_capture() {
        let console = ConsoleMode::from(Handle::current_in_handle().unwrap());
        let before = console.mode().unwrap();
        console.set_mode(SHELL_MODE).unwrap();

        enable_raw_mode().unwrap();
        enable_mouse_capture().unwrap();
        enable_bracketed_paste().unwrap();
        let enabled = console.mode().unwrap();
        disable_raw_mode().unwrap();
        disable_mouse_capture().unwrap();
        disable_bracketed_paste().unwrap();
        let restored = console.mode().unwrap();

        console.set_mode(before).unwrap();
        assert_eq!(enabled, 0x03b8);
        assert_eq!(restored, SHELL_MODE);
    }

    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn bracketed_paste_leaves_vt_input_on_if_it_was_on_before() {
        let console = ConsoleMode::from(Handle::current_in_handle().unwrap());
        let before = console.mode().unwrap();
        let vt_shell_mode = SHELL_MODE | ENABLE_VIRTUAL_TERMINAL_INPUT;
        console.set_mode(vt_shell_mode).unwrap();

        enable_bracketed_paste().unwrap();
        disable_bracketed_paste().unwrap();
        let restored = console.mode().unwrap();

        console.set_mode(before).unwrap();
        assert_eq!(restored, vt_shell_mode);
    }
}
