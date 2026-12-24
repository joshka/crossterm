//! This is a WINDOWS specific implementation for input related action.

use std::convert::TryFrom;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use crossterm_winapi::{ConsoleMode, Handle};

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
}
