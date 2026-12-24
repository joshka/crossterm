//! Decodes the key reports of [Win32 input mode].
//!
//! VT input alone can't tell Shift+Enter from Enter, or Ctrl+Shift+C from Ctrl+C, and has no key
//! releases. In this mode the console sends each key record in full instead, as
//! `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`: virtual key, scan code, UTF-16 unit, key down, control key
//! state and repeat count.
//!
//! [Win32 input mode]: https://github.com/microsoft/terminal/blob/main/doc/specs/%234999%20-%20Improved%20keyboard%20handling%20in%20Conpty.md

use crossterm_winapi::{InputRecord, KeyEventRecord};
use winapi::um::wincon::{INPUT_RECORD, KEY_EVENT};

/// The longest report: `CSI`, four `u16`, a digit, a `u32`, five separators and `_`.
#[cfg(feature = "bracketed-paste")]
const MAX_LEN: usize = 2 + 4 * 5 + 1 + 10 + 5 + 1;

/// Returns the key record in a report, or `None` if the sequence is something else.
pub(crate) fn decode(sequence: &[u8]) -> Option<KeyEventRecord> {
    let fields = sequence.strip_prefix(b"\x1b[")?.strip_suffix(b"_")?;
    let mut fields = std::str::from_utf8(fields).ok()?.split(';');

    // SAFETY: INPUT_RECORD is plain data, so all zero bytes is a valid value.
    let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
    record.EventType = KEY_EVENT;
    // SAFETY: EventType marks the union as holding a KEY_EVENT_RECORD.
    let key = unsafe { record.Event.KeyEvent_mut() };
    key.wVirtualKeyCode = fields.next()?.parse().ok()?;
    key.wVirtualScanCode = fields.next()?.parse().ok()?;
    // SAFETY: The wide character variant is the one crossterm reads.
    unsafe { *key.uChar.UnicodeChar_mut() = fields.next()?.parse().ok()? };
    key.bKeyDown = i32::from(fields.next()?.parse::<u8>().ok()? != 0);
    key.dwControlKeyState = fields.next()?.parse().ok()?;
    key.wRepeatCount = fields.next()?.parse().ok()?;
    if fields.next().is_some() {
        return None;
    }

    match InputRecord::from(record) {
        InputRecord::KeyEvent(key) => Some(key),
        _ => None,
    }
}

/// Puts back the tabs and newlines that the console sent as key reports in the middle of a paste.
///
/// Windows Terminal 1.24 sends the text of a paste as it is, except that each of those characters
/// is a report of a press followed by one of a release. Any other report is part of the text.
#[cfg(feature = "bracketed-paste")]
pub(crate) fn unwrap_whitespace(paste: String) -> String {
    let mut rest = paste.as_str();
    let mut text = String::new();
    while let Some(start) = rest.find("\x1b[") {
        text.push_str(&rest[..start]);
        rest = &rest[start..];
        let (character, len) = whitespace_key(rest).unwrap_or(('\x1b', 1));
        text.push(character);
        rest = &rest[len..];
    }
    if text.is_empty() {
        return paste;
    }
    text + rest
}

/// Returns the character and length of a press and release of a whitespace key at the start of
/// `text`.
#[cfg(feature = "bracketed-paste")]
fn whitespace_key(text: &str) -> Option<(char, usize)> {
    let (press, press_len) = leading_report(text)?;
    let (mut release, release_len) = leading_report(&text[press_len..])?;
    let is_whitespace = matches!(press.u_char, 0x09 | 0x0a | 0x0d);
    if !is_whitespace || !press.key_down || release.key_down {
        return None;
    }
    release.key_down = true;
    let character = char::from_u32(u32::from(press.u_char))?;
    (press == release).then_some((character, press_len + release_len))
}

#[cfg(feature = "bracketed-paste")]
fn leading_report(text: &str) -> Option<(KeyEventRecord, usize)> {
    let end = text.bytes().take(MAX_LEN).position(|byte| byte == b'_')? + 1;
    Some((decode(&text.as_bytes()[..end])?, end))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn decodes_shift_enter() {
        let key = decode(b"\x1b[13;28;13;1;16;1_").unwrap();
        assert_eq!(key.virtual_key_code, 13);
        assert_eq!(key.virtual_scan_code, 28);
        assert_eq!(key.u_char, 13);
        assert!(key.key_down);
        assert!(key.control_key_state.has_state(16));
        assert_eq!(key.repeat_count, 1);
    }

    #[rstest]
    #[case::too_few_fields(b"\x1b[13;28;13;1;16_")]
    #[case::too_many_fields(b"\x1b[13;28;13;1;16;1;1_")]
    #[case::out_of_range(b"\x1b[65536;28;13;1;16;1_")]
    #[case::other_final_byte(b"\x1b[13;28;13;1;16;1~")]
    fn rejects_other_sequences(#[case] sequence: &[u8]) {
        assert_eq!(decode(sequence), None);
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn unwraps_only_whole_whitespace_keys() {
        let enter_press = "\x1b[13;28;13;1;0;1_";
        let enter = "\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_";
        let tab = "\x1b[9;15;9;1;0;1_\x1b[9;15;9;0;0;1_";
        let letter = "\x1b[65;30;97;1;0;1_\x1b[65;30;97;0;0;1_";
        assert_eq!(
            unwrap_whitespace(format!("界__{enter_press}{enter}b{tab}{letter}\x1b[A")),
            format!("界__{enter_press}\rb\t{letter}\x1b[A")
        );
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn unwraps_a_paste_that_starts_with_whitespace() {
        let enter = "\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_";
        assert_eq!(unwrap_whitespace(format!("{enter}a")), "\ra");
        assert_eq!(unwrap_whitespace("a\tb".to_string()), "a\tb");
    }
}
