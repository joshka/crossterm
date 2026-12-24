use std::{collections::VecDeque, time::Duration};

use crossterm_winapi::{Console, ConsoleMode, Handle, InputRecord, KeyEventRecord};
use winapi::um::winuser::VK_MENU;

use crate::event::{
    Event, KeyModifiers,
    sys::{
        parser::Parser,
        windows::{
            ENABLE_VIRTUAL_TERMINAL_INPUT, key_report, parse::MouseButtonsPressed, poll::WinApiPoll,
        },
    },
};

#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    internal::InternalEvent,
    source::EventSource,
    sys::windows::parse::{
        decode_utf16_unit, handle_key_event, handle_mouse_event, suppress_alt_numpad_duplicate,
    },
    timeout::PollTimeout,
};
use crate::terminal::sys::console_dimension;

pub(crate) struct WindowsEventSource {
    console: Console,
    /// The mode of the console that `console` reads from.
    console_mode: ConsoleMode,
    poll: WinApiPoll,
    /// Records read from the console but not yet turned into events.
    pending_records: std::vec::IntoIter<InputRecord>,
    /// Whether VT input was on when `pending_records` were read.
    vt_input: bool,
    /// Parses the escape sequences and text sent while VT input is on.
    parser: Parser,
    /// Parses the text inside key reports. The console can send a whole paste that way, with a
    /// report for each character of it and of the sequences around it.
    report_parser: Parser,
    /// Events that arrived in the middle of an escape sequence. They follow the sequence's event.
    held_events: VecDeque<Event>,
    /// The first half of a surrogate pair in VT input.
    vt_surrogate: Option<u16>,
    /// The same for text inside key reports, whose own characters come in between.
    report_surrogate: Option<u16>,
    /// The character that conhost may repeat after an Alt code. See
    /// [`suppress_alt_numpad_duplicate`].
    alt_numpad_pending: Option<u16>,
    surrogate_buffer: Option<u16>,
    mouse_buttons_pressed: MouseButtonsPressed,
}

impl WindowsEventSource {
    pub(crate) fn new() -> std::io::Result<WindowsEventSource> {
        let input_handle = Handle::current_in_handle()?;
        Ok(WindowsEventSource {
            console: Console::from(input_handle.clone()),
            console_mode: ConsoleMode::from(input_handle),

            #[cfg(not(feature = "event-stream"))]
            poll: WinApiPoll::new(),
            #[cfg(feature = "event-stream")]
            poll: WinApiPoll::new()?,

            pending_records: Default::default(),
            vt_input: false,
            parser: Parser::default(),
            report_parser: Parser::default(),
            held_events: VecDeque::new(),
            vt_surrogate: None,
            report_surrogate: None,
            alt_numpad_pending: None,
            surrogate_buffer: None,
            mouse_buttons_pressed: MouseButtonsPressed::default(),
        })
    }
}

impl EventSource for WindowsEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<InternalEvent>> {
        let poll_timeout = PollTimeout::new(timeout);

        loop {
            if let Some(event) = self.next_pending_event()? {
                return Ok(Some(InternalEvent::Event(event)));
            }

            let parser_wait = self.parser.next_wait(&poll_timeout);
            let report_wait = self.report_parser.next_wait(&poll_timeout);
            let wait = match (parser_wait, report_wait) {
                (Some(parser), Some(report)) => Some(parser.min(report)),
                (parser, report) => parser.or(report),
            };
            if self.poll.poll(wait)? == Some(true) {
                let mode = self.console_mode.mode()?;
                let records = self.console.read_console_input()?;
                if !records.is_empty() {
                    self.vt_input = mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0;
                    self.pending_records = records.into_iter();
                    // Even a zero-timeout poll must skip past records that produce no event.
                    continue;
                }
            } else {
                self.parser.release_expired();
                self.report_parser.release_expired();
                if let Some(event) = self.next_parsed_event() {
                    return Ok(Some(InternalEvent::Event(event)));
                }
            }

            if poll_timeout.elapsed() {
                return Ok(None);
            }
        }
    }

    fn has_unfinished_input(&self) -> bool {
        self.has_unfinished_sequence()
    }

    fn discard_unfinished_input(&mut self) {
        self.parser.discard_unfinished();
        self.report_parser.discard_unfinished();
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.poll.waker()
    }
}

impl WindowsEventSource {
    /// Returns the next event from the records already read.
    fn next_pending_event(&mut self) -> std::io::Result<Option<Event>> {
        loop {
            if let Some(event) = self.next_parsed_event() {
                return Ok(Some(event));
            }
            let Some(record) = self.pending_records.next() else {
                break;
            };
            if let Some(event) = self.parse_record(record) {
                self.held_events.push_back(event);
            }
        }

        if !self.has_unfinished_sequence() || self.console.number_of_console_input_events()? > 0 {
            return Ok(None);
        }
        // The console writes a whole sequence at once, so a lone ESC is the Escape key. Don't make
        // other events wait for a longer sequence, which may never be finished.
        self.parser.flush();
        self.report_parser.flush();
        Ok(self
            .next_parsed_event()
            .or_else(|| self.held_events.pop_front()))
    }

    /// Returns the next event in order, or `None` while a sequence is unfinished.
    fn next_parsed_event(&mut self) -> Option<Event> {
        loop {
            if let Some(InternalEvent::Event(event)) = self.report_parser.next() {
                return Some(event);
            }
            let Some(InternalEvent::Event(event)) = self.parser.next() else {
                break;
            };
            if let Some(event) = self.unwrap_key_reports(event) {
                return Some(event);
            }
        }
        if self.has_unfinished_sequence() {
            return None;
        }
        self.held_events.pop_front()
    }

    fn has_unfinished_sequence(&self) -> bool {
        self.parser.has_unfinished_sequence() || self.report_parser.has_unfinished_sequence()
    }

    /// Turns a key report into the event for its key. Other events stay as they are.
    ///
    /// Returns `None` if the report has no event, or if it holds text, which goes to
    /// `report_parser`.
    fn unwrap_key_reports(&mut self, event: Event) -> Option<Event> {
        let key = match event {
            #[cfg(feature = "bracketed-paste")]
            Event::Paste(text) => {
                return Some(Event::Paste(key_report::unwrap_whitespace(text)));
            }
            Event::Unknown(sequence) => match key_report::decode(sequence.as_bytes()) {
                Some(key) => key,
                None => return Some(Event::Unknown(sequence)),
            },
            event => return Some(event),
        };

        // A record without a virtual key is a character of a paste or of a sequence. Keys that the
        // console sends in the middle of either are too.
        let has_modifiers = !KeyModifiers::from(&key.control_key_state).is_empty();
        let is_key = key.virtual_key_code != 0 || has_modifiers;
        if is_key && !self.report_parser.has_unfinished_sequence() {
            return handle_key_event(key, &mut self.surrogate_buffer);
        }
        if is_vt_text(&key) {
            advance_utf16(
                &mut self.report_parser,
                &mut self.report_surrogate,
                key.u_char,
            );
        }
        None
    }

    fn parse_record(&mut self, record: InputRecord) -> Option<Event> {
        let InputRecord::KeyEvent(key) = record else {
            self.alt_numpad_pending = None;
            return self.parse_console_record(record);
        };
        if !self.vt_input {
            self.alt_numpad_pending = None;
            return handle_key_event(key, &mut self.surrogate_buffer);
        }

        let is_duplicate = suppress_alt_numpad_duplicate(
            &mut self.alt_numpad_pending,
            key.virtual_key_code,
            key.key_down,
            key.u_char,
            KeyModifiers::from(&key.control_key_state).contains(KeyModifiers::ALT),
        );
        if is_duplicate {
            return None;
        }
        if is_vt_text(&key) {
            advance_utf16(&mut self.parser, &mut self.vt_surrogate, key.u_char);
            return None;
        }
        // Some versions of conhost send a press and a release for each character of a paste and of
        // the sequences around it. The press is the text, so the release isn't a key.
        let is_synthesized = key.virtual_key_code == 0 && key.u_char != 0;
        if is_synthesized || self.parser.has_unfinished_paste() {
            return None;
        }
        handle_key_event(key, &mut self.surrogate_buffer)
    }

    fn parse_console_record(&mut self, record: InputRecord) -> Option<Event> {
        match record {
            InputRecord::MouseEvent(record) => {
                let mouse_event = handle_mouse_event(record, &self.mouse_buttons_pressed);
                self.mouse_buttons_pressed = MouseButtonsPressed {
                    left: record.button_state.left_button(),
                    right: record.button_state.right_button(),
                    middle: record.button_state.middle_button(),
                };
                mouse_event
            }
            InputRecord::WindowBufferSizeEvent(record) => Some(Event::Resize(
                console_dimension(record.size.x),
                console_dimension(record.size.y),
            )),
            InputRecord::FocusEvent(record) if record.set_focus => Some(Event::FocusGained),
            InputRecord::FocusEvent(_) => Some(Event::FocusLost),
            _ => None,
        }
    }
}

/// Passes one UTF-16 unit of VT input to the parser, once the character is complete.
fn advance_utf16(parser: &mut Parser, surrogate_buffer: &mut Option<u16>, unit: u16) {
    if let Some(ch) = decode_utf16_unit(surrogate_buffer, unit) {
        let mut utf8 = [0; 4];
        parser.advance(ch.encode_utf8(&mut utf8).as_bytes(), true);
    }
}

/// Whether a key record carries a character of VT input.
fn is_vt_text(key: &KeyEventRecord) -> bool {
    // Characters that the keyboard layout can't type arrive on the release of the Alt key.
    let is_alt_code = i32::from(key.virtual_key_code) == VK_MENU;
    key.u_char != 0 && (key.key_down || is_alt_code)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[cfg(feature = "bracketed-paste")]
    use crossterm_winapi::ConsoleMode;
    use crossterm_winapi::{Handle, InputRecord};
    use serial_test::serial;
    #[cfg(feature = "bracketed-paste")]
    use winapi::um::{
        wincon::ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        winuser::{VK_MENU, VK_RETURN, VK_UP},
    };
    use winapi::um::{
        wincon::{
            FOCUS_EVENT, FlushConsoleInputBuffer, INPUT_RECORD, KEY_EVENT, SHIFT_PRESSED,
            WriteConsoleInputW,
        },
        winuser::{VK_ESCAPE, VK_SHIFT},
    };

    use super::WindowsEventSource;
    #[cfg(feature = "bracketed-paste")]
    use crate::event::{
        DisableBracketedPaste, EnableBracketedPaste,
        sys::windows::{disable_bracketed_paste, enable_bracketed_paste},
    };
    use crate::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, internal::InternalEvent,
        source::EventSource,
    };

    fn key_down_record(virtual_key_code: i32, u_char: u16) -> INPUT_RECORD {
        // SAFETY: INPUT_RECORD is plain data, so all zero bytes is a valid value.
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        record.EventType = KEY_EVENT;
        // SAFETY: EventType marks the union as holding a KEY_EVENT_RECORD.
        let key_event = unsafe { record.Event.KeyEvent_mut() };
        key_event.bKeyDown = 1;
        key_event.wRepeatCount = 1;
        key_event.wVirtualKeyCode = virtual_key_code as u16;
        key_event.dwControlKeyState = SHIFT_PRESSED;
        // SAFETY: The wide character variant is the one crossterm reads.
        unsafe { *key_event.uChar.UnicodeChar_mut() = u_char };
        record
    }

    fn clear_console_input() {
        let handle = Handle::current_in_handle().unwrap();
        // SAFETY: The handle is a console input handle.
        assert_ne!(unsafe { FlushConsoleInputBuffer(*handle) }, 0);
    }

    fn write_console_records(records: &[INPUT_RECORD]) {
        clear_console_input();
        let handle = Handle::current_in_handle().unwrap();
        let mut written = 0;
        // SAFETY: The handle is a console input handle and `records` outlives the call.
        unsafe {
            assert_ne!(
                WriteConsoleInputW(
                    *handle,
                    records.as_ptr(),
                    records.len() as u32,
                    &mut written
                ),
                0
            );
        }
        assert_eq!(written, records.len() as u32);
    }

    #[test]
    #[serial]
    fn zero_timeout_read_skips_records_without_events() {
        write_console_records(&[
            key_down_record(VK_SHIFT, 0),
            key_down_record('A' as i32, 'A' as u16),
        ]);

        let mut source = WindowsEventSource::new().unwrap();
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('A'),
                KeyModifiers::SHIFT
            ))))
        );
    }

    #[test]
    #[serial]
    fn reads_queued_keys_in_one_batch_and_returns_each_in_order() {
        write_console_records(&[
            key_down_record('A' as i32, 'A' as u16),
            key_down_record('B' as i32, 'B' as u16),
        ]);

        let mut source = WindowsEventSource::new().unwrap();
        let shifted_key = |c| {
            Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::SHIFT,
            ))))
        };
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            shifted_key('A')
        );
        assert_eq!(source.console.number_of_console_input_events().unwrap(), 0);
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            shifted_key('B')
        );
        assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn vt_input_delivers_a_paste_as_one_event() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records = vt_records("\x1b[200~one\r😀\x1b[201~");

        let paste = Event::Paste("one\r😀".to_string());
        assert_eq!(source.next_pending_event().unwrap(), Some(paste));
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    /// conhost releases from 2023 send a press and a release for each pasted character, and type
    /// characters that aren't on the keyboard layout as Alt codes.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn vt_input_ignores_releases_and_keeps_alt_codes_in_a_paste() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records = "\x1b[200~"
            .chars()
            .flat_map(|c| {
                [
                    key_record(0, c as u16, true),
                    key_record(0, c as u16, false),
                ]
            })
            .chain([
                key_record('A' as i32, 'a' as u16, true),
                key_record('A' as i32, 'a' as u16, false),
                key_record(VK_MENU, 0, true),
                key_record(VK_MENU, '→' as u16, false),
            ])
            .chain("\x1b[201~".chars().flat_map(|c| {
                [
                    key_record(0, c as u16, true),
                    key_record(0, c as u16, false),
                ]
            }))
            .map(InputRecord::from)
            .collect::<Vec<_>>()
            .into_iter();

        let paste = Event::Paste("a→".to_string());
        assert_eq!(source.next_pending_event().unwrap(), Some(paste));
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    #[test]
    #[serial]
    fn vt_input_reports_escape_before_its_release() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records = vec![
            InputRecord::from(key_record(0, 0x1b, true)),
            InputRecord::from(key_record(VK_ESCAPE, 0x1b, false)),
        ]
        .into_iter();

        let press = KeyEvent::from(KeyCode::Esc);
        let release = press.with_kind(KeyEventKind::Release);
        assert_eq!(source.next_pending_event().unwrap(), Some(press.into()));
        assert_eq!(source.next_pending_event().unwrap(), Some(release.into()));
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    #[test]
    #[serial]
    fn unfinished_paste_does_not_block_other_events() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        // SAFETY: INPUT_RECORD is plain data, so all zero bytes is a valid value.
        let mut focus_lost: INPUT_RECORD = unsafe { std::mem::zeroed() };
        focus_lost.EventType = FOCUS_EVENT;
        source.vt_input = true;
        source.pending_records = vt_records("\x1b[200~unfinished")
            .chain([InputRecord::from(focus_lost)])
            .collect::<Vec<_>>()
            .into_iter();

        let event = source.next_pending_event().unwrap();
        assert_eq!(event, Some(Event::FocusLost));
    }

    /// Goes through the console, which turns the arrow key into an escape sequence.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn console_sends_keys_and_pastes_while_bracketed_paste_is_enabled() {
        let console_mode = ConsoleMode::from(Handle::current_in_handle().unwrap());
        let before = console_mode.mode().unwrap();
        enable_bracketed_paste().unwrap();
        write_console_records(&[
            key_record(VK_UP, 0, true),
            key_record(0, 0x1b, true),
            key_record(0, '[' as u16, true),
            key_record(0, '2' as u16, true),
            key_record(0, '0' as u16, true),
            key_record(0, '0' as u16, true),
            key_record(0, '~' as u16, true),
            key_record(0, 'a' as u16, true),
            key_record(0, '\r' as u16, true),
            key_record(0, 'b' as u16, true),
            key_record(0, 0x1b, true),
            key_record(0, '[' as u16, true),
            key_record(0, '2' as u16, true),
            key_record(0, '0' as u16, true),
            key_record(0, '1' as u16, true),
            key_record(0, '~' as u16, true),
        ]);

        let mut source = WindowsEventSource::new().unwrap();
        let first = source.try_read(Some(Duration::ZERO)).unwrap();
        let second = source.try_read(Some(Duration::ZERO)).unwrap();
        disable_bracketed_paste().unwrap();
        let after = console_mode.mode().unwrap();

        let up = Event::Key(KeyCode::Up.into());
        let paste = Event::Paste("a\rb".to_string());
        assert_eq!(first, Some(InternalEvent::Event(up)));
        assert_eq!(second, Some(InternalEvent::Event(paste)));
        assert_eq!(after, before);
    }

    #[test]
    #[serial]
    fn key_reports_keep_modifiers_and_releases() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records = vt_records(
            "\x1b[13;28;13;1;16;1_\x1b[13;28;13;0;16;1_\x1b[67;46;3;1;24;1_\x1b[1;5D\x1b[27;1;27;1;0;1_",
        );

        let shift_enter = KeyEvent::shift(KeyCode::Enter);
        for event in [
            shift_enter,
            shift_enter.with_kind(KeyEventKind::Release),
            KeyEvent::new(
                KeyCode::Char('C'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            KeyEvent::ctrl(KeyCode::Left),
            KeyCode::Esc.into(),
        ] {
            assert_eq!(source.next_pending_event().unwrap(), Some(event.into()));
        }
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    /// Windows Terminal 1.18 sends a press and a release report for each character of a paste and of
    /// the sequences around it.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn paste_in_key_reports_is_one_event() {
        clear_console_input();
        let text = "\r\n有\t🦀\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_\n";
        let mut reports = String::new();
        for unit in format!("\x1b[200~{text}\x1b[201~").encode_utf16() {
            reports += &format!("\x1b[0;0;{unit};1;0;1_\x1b[0;0;{unit};0;0;1_");
        }
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records = vt_records(&(reports + "\x1b[13;28;13;1;16;1_"));

        let paste = Event::Paste(text.to_string());
        let shift_enter = KeyEvent::shift(KeyCode::Enter);
        assert_eq!(source.next_pending_event().unwrap(), Some(paste));
        assert_eq!(
            source.next_pending_event().unwrap(),
            Some(shift_enter.into())
        );
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    /// Windows Terminal 1.24 sends a paste as it is, except for whitespace.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn key_reports_for_whitespace_stay_in_the_paste() {
        clear_console_input();
        let mut source = WindowsEventSource::new().unwrap();
        source.vt_input = true;
        source.pending_records =
            vt_records("\x1b[200~a\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_b\x1b[201~");

        let paste = Event::Paste("a\rb".to_string());
        assert_eq!(source.next_pending_event().unwrap(), Some(paste));
        assert_eq!(source.next_pending_event().unwrap(), None);
    }

    /// The terminal sends a paste as it is or in key reports, which have a parser of their own.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn discarded_paste_is_dropped_once_it_ends() {
        let as_reports = |text: &str| -> String {
            text.encode_utf16()
                .map(|unit| format!("\x1b[0;0;{unit};1;0;1_"))
                .collect()
        };
        let (start, end) = ("\x1b[200~one\r", "two\x1b[201~");
        for (start, end) in [
            (start.to_string(), end.to_string()),
            (as_reports(start), as_reports(end)),
        ] {
            clear_console_input();
            let mut source = WindowsEventSource::new().unwrap();
            source.vt_input = true;
            source.pending_records = vt_records(&start);
            assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
            assert!(source.has_unfinished_input());

            source.discard_unfinished_input();
            source.pending_records = vt_records(&(end + "y"));

            let key = KeyEvent::from('y');
            assert_eq!(source.next_pending_event().unwrap(), Some(key.into()));
            assert_eq!(source.next_pending_event().unwrap(), None);
        }
    }

    /// Goes through the console, which turns the keys into reports.
    #[test]
    #[serial]
    #[cfg(feature = "bracketed-paste")]
    fn console_keeps_shift_enter_while_bracketed_paste_is_enabled() {
        let input_mode = ConsoleMode::from(Handle::current_in_handle().unwrap());
        let output_mode = ConsoleMode::from(Handle::current_out_handle().unwrap());
        let input_before = input_mode.mode().unwrap();
        let output_before = output_mode.mode().unwrap();
        let mut console = std::fs::OpenOptions::new()
            .write(true)
            .open("CONOUT$")
            .unwrap();
        output_mode
            .set_mode(output_before | ENABLE_VIRTUAL_TERMINAL_PROCESSING)
            .unwrap();
        crate::execute!(console, EnableBracketedPaste).unwrap();

        let mut press = key_record(VK_RETURN, '\r' as u16, true);
        let mut release = key_record(VK_RETURN, '\r' as u16, false);
        for record in [&mut press, &mut release] {
            // SAFETY: `key_record` returns a KEY_EVENT record.
            unsafe { record.Event.KeyEvent_mut() }.dwControlKeyState = SHIFT_PRESSED;
        }
        write_console_records(&[press, release]);
        let mut source = WindowsEventSource::new().unwrap();
        let events = [(); 3].map(|()| source.try_read(Some(Duration::ZERO)).unwrap());

        crate::execute!(console, DisableBracketedPaste).unwrap();
        write_console_records(&[press]);
        let after_disable = source.try_read(Some(Duration::ZERO)).unwrap();
        let input_after = input_mode.mode().unwrap();
        output_mode.set_mode(output_before).unwrap();

        let shift_enter = KeyEvent::shift(KeyCode::Enter);
        let shift_enter_release = shift_enter.with_kind(KeyEventKind::Release);
        assert_eq!(
            events,
            [
                Some(InternalEvent::Event(shift_enter.into())),
                Some(InternalEvent::Event(shift_enter_release.into())),
                None,
            ]
        );
        assert_eq!(
            after_disable,
            Some(InternalEvent::Event(shift_enter.into()))
        );
        assert_eq!(input_after, input_before);
    }

    /// Text as the console sends it while VT input is on: one press for each UTF-16 unit.
    fn vt_records(text: &str) -> std::vec::IntoIter<InputRecord> {
        text.encode_utf16()
            .map(|unit| InputRecord::from(key_record(0, unit, true)))
            .collect::<Vec<_>>()
            .into_iter()
    }

    fn key_record(virtual_key_code: i32, u_char: u16, key_down: bool) -> INPUT_RECORD {
        let mut record = key_down_record(virtual_key_code, u_char);
        // SAFETY: `key_down_record` returns a KEY_EVENT record.
        let key_event = unsafe { record.Event.KeyEvent_mut() };
        key_event.bKeyDown = key_down.into();
        key_event.dwControlKeyState = 0;
        record
    }
}
