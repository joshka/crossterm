//! Incremental input parser shared by the event sources.
//!
//! The [`Framer`] finds where each escape sequence ends, [`parse_event`] turns it into an event, and
//! a sequence that has no event becomes an [`Event::Unknown`].
//!
//! Bytes can't tell a reply that is still arriving from a key such as Alt+], which sends the same
//! two bytes as the start of an OSC. So an unfinished sequence is held for a while. After that it
//! is keys, unless it already looks like a reply: the contents of a reply never become keys, because
//! another program may have chosen them.

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::event::{
    EscapeSequence, Event, KeyCode, KeyEvent, KeyModifiers, SequenceKind,
    internal::InternalEvent,
    sys::{
        frame::{Framer, Kind, Step},
        parse::parse_event,
    },
    timeout::PollTimeout,
};

const INITIAL_BUFFER_CAPACITY: usize = 256;

/// The most capacity the buffer keeps between sequences. A bracketed paste grows it to the size
/// of the paste, and it would otherwise stay that large for the rest of the process.
const MAX_RETAINED_BUFFER_CAPACITY: usize = 64 * 1024;

/// How long after its last byte an unfinished sequence that may be keys is held. A terminal writes a
/// sequence in one go, so a gap this long means that someone is typing. Vim waits as long.
const KEY_DELAY: Duration = Duration::from_millis(100);

/// How long after its last byte an unfinished reply is held. A slow connection can split one.
const REPLY_DELAY: Duration = Duration::from_secs(1);

/// The most bytes kept of a CSI or SS3 sequence. The rest is read and dropped.
const MAX_CONTROL_LEN: usize = 4 * 1024;

/// The most bytes kept of a string, such as a clipboard reply. The rest is read and dropped.
const MAX_STRING_LEN: usize = 1024 * 1024;

/// Whether a query is waiting for its reply. An unfinished sequence is then more likely to be a reply
/// that was split than a key, so it's held until the query is done.
pub(crate) static EXPECTING_REPLY: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub(crate) struct Parser {
    /// The bytes of the event in progress, up to the limit for its kind.
    buffer: Vec<u8>,
    framer: Framer,
    /// Whether the buffer holds an escape sequence that the framer is still reading.
    framing: bool,
    /// Whether another `ESC` came right before the sequence, so it may be a key with Alt.
    after_escape: bool,
    /// When the last byte arrived.
    last_input: Instant,
    /// When to start counting the time that an unfinished sequence is held.
    held_from: Instant,
    expecting_reply: &'static AtomicBool,
    /// Whether to drop the input that the unfinished sequence turns out to be.
    discarding: bool,
    /// Parsed events, and others that must keep their place among them, such as a resize.
    pub(crate) internal_events: VecDeque<InternalEvent>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            buffer: Vec::with_capacity(INITIAL_BUFFER_CAPACITY),
            framer: Framer::default(),
            framing: false,
            after_escape: false,
            last_input: Instant::now(),
            held_from: Instant::now(),
            expecting_reply: &EXPECTING_REPLY,
            discarding: false,
            // One read is 1024 bytes, and a sequence is about 8 bytes long.
            internal_events: VecDeque::with_capacity(128),
        }
    }
}

impl Parser {
    /// Parses the bytes of one read. `more` is whether the terminal has more input waiting.
    pub(crate) fn advance(&mut self, buffer: &[u8], more: bool) {
        self.advance_at(buffer, more, Instant::now());
    }

    fn advance_at(&mut self, buffer: &[u8], more: bool, now: Instant) {
        if buffer.is_empty() {
            return;
        }
        let typed = now.saturating_duration_since(self.last_input) >= KEY_DELAY;
        self.last_input = now;
        self.held_from = now;
        if let [byte @ (0x03 | 0x1A | 0x1C)] = *buffer {
            // Ctrl+C, Ctrl+Z or Ctrl+\. Let people quit while a reply is unfinished.
            if typed && !more && self.framing && self.is_reply() {
                self.parse_plain(&[byte], false);
                return;
            }
        }
        self.push_all(buffer, more);
    }

    /// When the sequence in progress has waited long enough to call [`Parser::release_expired`].
    pub(crate) fn deadline(&self) -> Option<Instant> {
        if !self.framing {
            return None;
        }
        #[cfg(feature = "bracketed-paste")]
        if self.framer.kind() == Some(Kind::BracketedPaste) {
            return None;
        }
        let is_esc = self.buffer == [0x1B];
        let delay = if is_esc || (self.may_be_keys() && !self.expects_reply()) {
            KEY_DELAY
        } else {
            REPLY_DELAY
        };
        Some(self.held_from + delay)
    }

    /// How long to wait for input: until time is up, or until an unfinished sequence is given up on.
    pub(crate) fn next_wait(&self, timeout: &PollTimeout) -> Option<Duration> {
        let release = self
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        match (timeout.leftover(), release) {
            (Some(timeout), Some(release)) => Some(timeout.min(release)),
            (timeout, release) => timeout.or(release),
        }
    }

    /// Reports a lone `ESC` as the Escape key, because nothing can follow it anymore.
    ///
    /// A longer unfinished sequence, such as a paste that is still arriving, stays.
    #[cfg(any(windows, test))]
    pub(crate) fn flush(&mut self) {
        if self.framing && self.buffer == [0x1B] {
            self.discard_if_ended(|parser| {
                if parser.after_escape {
                    parser.push_alt_escape();
                } else {
                    parser.release();
                }
            });
        }
    }

    /// Whether the start of a sequence is buffered.
    pub(crate) fn has_unfinished_sequence(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// Drops the input in the unfinished sequence, if any, once it ends. Replies are kept.
    pub(crate) fn discard_unfinished(&mut self) {
        self.discarding = self.has_unfinished_sequence();
    }

    /// Runs `step`, and drops the input it produces if it ends a sequence that is being discarded.
    fn discard_if_ended(&mut self, step: impl FnOnce(&mut Self)) {
        let discarding = std::mem::take(&mut self.discarding);
        let kept = self.internal_events.len();
        step(self);
        if !discarding {
            return;
        }
        if self.internal_events.len() == kept && self.has_unfinished_sequence() {
            self.discarding = true;
            return;
        }
        let ended = self.internal_events.split_off(kept);
        let is_kept = |event: &InternalEvent| {
            let InternalEvent::Event(event) = event;
            !event.is_input()
        };
        self.internal_events
            .extend(ended.into_iter().filter(is_kept));
    }

    /// Whether the start of a paste is buffered, but not its end.
    #[cfg(any(windows, all(test, feature = "bracketed-paste")))]
    pub(crate) fn has_unfinished_paste(&self) -> bool {
        #[cfg(feature = "bracketed-paste")]
        let unfinished = self.framing && self.framer.kind() == Some(Kind::BracketedPaste);
        #[cfg(not(feature = "bracketed-paste"))]
        let unfinished = false;
        unfinished
    }

    /// Gives up on a sequence whose end hasn't arrived in time.
    ///
    /// Only call this when the terminal has no input waiting. The end may be there already if the
    /// app was busy.
    pub(crate) fn release_expired(&mut self) {
        self.release_expired_at(Instant::now());
    }

    fn release_expired_at(&mut self, now: Instant) {
        // Releasing a sequence as keys can start another one.
        while self.deadline().is_some_and(|deadline| now >= deadline) {
            if self.buffer != [0x1B] && self.expects_reply() {
                self.held_from = now;
                return;
            }
            self.discard_if_ended(Self::release);
        }
    }

    fn expects_reply(&self) -> bool {
        self.expecting_reply.load(Ordering::SeqCst)
    }

    fn push_all(&mut self, bytes: &[u8], more: bool) {
        for (index, &byte) in bytes.iter().enumerate() {
            let more = more || index + 1 < bytes.len();
            self.discard_if_ended(|parser| parser.push(byte, more));
        }
    }

    fn push(&mut self, byte: u8, more: bool) {
        if self.buffer.is_empty() && byte == 0x1B {
            self.framer.reset();
            self.framing = true;
        }
        if !self.framing {
            self.buffer.push(byte);
            self.parse_buffer(more);
            return;
        }

        if self.buffer == [0x1B] {
            // Only `[` or `O` can continue `ESC ESC`, such as Alt+Up. Any other byte is the next key.
            if self.after_escape && !matches!(byte, b'[' | b'O') {
                self.push_alt_escape();
                self.push(byte, more);
                return;
            }
            if byte == 0x1B {
                self.after_escape = true;
                if !more {
                    self.push_alt_escape();
                }
                return;
            }
        }

        let step = self.framer.push(byte);
        match step {
            Step::Pending => {
                self.keep(byte);
                if self.buffer == [0x1B] && !more && !self.expects_reply() {
                    self.release();
                }
            }
            Step::Complete(kind) => {
                self.keep(byte);
                self.framing = false;
                self.complete(kind);
            }
            Step::NotASequence => {
                self.framing = false;
                self.buffer.push(byte);
                self.parse_buffer(more);
            }
            Step::Aborted { replay: 2 } if self.is_reply() => {
                // An `ESC` in the contents of a reply. What follows it must not become keys.
                self.keep(byte);
                if let Some(kind) = self.framer.kind() {
                    self.framer.resume_string(kind, byte);
                }
            }
            Step::Aborted { replay } => {
                // The first of two replayed bytes is an `ESC` that is already in the buffer.
                if replay == 2 && self.buffer.len() + 1 == self.framer.len() {
                    self.buffer.pop();
                }
                self.release();
                if replay == 2 {
                    self.push(0x1B, true);
                }
                self.push(byte, more);
            }
        }
    }

    /// Adds a byte to the sequence, unless it is too long already.
    fn keep(&mut self, byte: u8) {
        let limit = match self.framer.kind() {
            #[cfg(feature = "bracketed-paste")]
            Some(Kind::BracketedPaste) => usize::MAX,
            Some(kind) if kind.is_string() => MAX_STRING_LEN,
            _ => MAX_CONTROL_LEN,
        };
        if self.buffer.len() < limit {
            self.buffer.push(byte);
        }
    }

    fn is_truncated(&self) -> bool {
        self.framer.len() > self.buffer.len()
    }

    /// Parses a character or a key, once all of its bytes are there.
    fn parse_buffer(&mut self, more: bool) {
        match parse_event(&self.buffer, more) {
            Ok(Some(event)) => {
                self.internal_events.push_back(event);
                self.clear_buffer();
            }
            Ok(None) => {}
            Err(_) => self.clear_buffer(),
        }
    }

    fn parse_plain(&mut self, bytes: &[u8], more: bool) {
        if let Ok(Some(event)) = parse_event(bytes, more) {
            self.internal_events.push_back(event);
        }
    }

    fn push_alt_escape(&mut self) {
        self.after_escape = false;
        self.framing = false;
        self.clear_buffer();
        let key = KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT);
        self.internal_events
            .push_back(InternalEvent::Event(key.into()));
    }

    /// Reports the `ESC` before a sequence that isn't a key as a key of its own.
    fn push_earlier_escape(&mut self) {
        if std::mem::take(&mut self.after_escape) {
            let esc = Event::Key(KeyCode::Esc.into());
            self.internal_events.push_back(InternalEvent::Event(esc));
        }
    }

    /// Turns a finished sequence into an event.
    fn complete(&mut self, kind: Kind) {
        if !kind.is_string() && !self.is_truncated() {
            if let Ok(Some(mut event)) = parse_event(&self.buffer, false) {
                match &mut event {
                    InternalEvent::Event(Event::Key(key)) if self.after_escape => {
                        key.modifiers |= KeyModifiers::ALT;
                        self.after_escape = false;
                    }
                    _ => self.push_earlier_escape(),
                }
                self.internal_events.push_back(event);
                self.clear_buffer();
                return;
            }
        }
        self.push_unknown(kind, self.is_truncated());
    }

    /// Ends a sequence that can't be finished: reports it as keys, or as a truncated sequence.
    fn release(&mut self) {
        self.framing = false;
        self.push_earlier_escape();
        if self.buffer == [0x1B] {
            self.clear_buffer();
            let esc = Event::Key(KeyCode::Esc.into());
            self.internal_events.push_back(InternalEvent::Event(esc));
            return;
        }
        if let Some(kind) = self.framer.kind() {
            if !self.may_be_keys() && !self.has_reply_prefix() {
                self.push_unknown(kind, true);
                return;
            }
        }

        let bytes = std::mem::take(&mut self.buffer);
        if let Ok(Some(InternalEvent::Event(Event::Key(mut key)))) =
            parse_event(&bytes[1..2], false)
        {
            key.modifiers |= KeyModifiers::ALT;
            let key = InternalEvent::Event(Event::Key(key));
            self.internal_events.push_back(key);
        }
        self.push_all(&bytes[2..], false);
    }

    fn push_unknown(&mut self, kind: Kind, truncated: bool) {
        self.push_earlier_escape();
        let kind = match kind {
            Kind::Csi | Kind::X10Mouse | Kind::LinuxFunctionKey => SequenceKind::Csi,
            #[cfg(feature = "bracketed-paste")]
            Kind::BracketedPaste => SequenceKind::Csi,
            Kind::Ss3 => SequenceKind::Ss3,
            Kind::Osc => SequenceKind::Osc,
            Kind::Dcs => SequenceKind::Dcs,
            Kind::Apc => SequenceKind::Apc,
            Kind::Pm => SequenceKind::Pm,
            Kind::Sos => SequenceKind::Sos,
        };
        let sequence = EscapeSequence::new(kind, self.buffer.clone(), truncated);
        self.internal_events
            .push_back(InternalEvent::Event(Event::Unknown(sequence)));
        self.clear_buffer();
    }

    /// Whether the unfinished sequence is more likely to be a key with Alt, and any typed after it.
    fn may_be_keys(&self) -> bool {
        let is_string = self.framer.kind().is_some_and(Kind::is_string);
        self.buffer.len() <= 2 || (is_string && !self.is_reply() && !self.has_reply_prefix())
    }

    /// Whether the unfinished sequence is a string that starts the way replies do.
    fn is_reply(&self) -> bool {
        let contents = self.buffer.get(2..).unwrap_or_default();
        let after_number = contents.iter().find(|byte| !byte.is_ascii_digit());
        let has_number = contents.first().is_some_and(u8::is_ascii_digit);
        match self.framer.kind() {
            // `ESC ] number ;`, or the icon and title reports `ESC ] L` and `ESC ] l`.
            Some(Kind::Osc) if has_number => after_number == Some(&b';'),
            Some(Kind::Osc) => matches!(contents.first(), Some(b'L' | b'l' | b'I')),
            // `ESC P 1 $ r`, `ESC P 1 + r`, `ESC P > |` and `ESC P ! |`.
            Some(Kind::Dcs) if has_number => {
                after_number.is_some_and(|byte| b";$+!|".contains(byte))
            }
            Some(Kind::Dcs) => matches!(contents.first(), Some(b'>' | b'!')),
            Some(Kind::Apc) => contents.first() == Some(&b'G'),
            _ => false,
        }
    }

    /// Whether the unfinished sequence is a string of digits, which is how most replies start. It
    /// holds nothing another program chose, so it is safe to report as keys.
    fn has_reply_prefix(&self) -> bool {
        matches!(self.framer.kind(), Some(Kind::Osc | Kind::Dcs))
            && self.buffer.len() > 2
            && self.buffer[2..].iter().all(u8::is_ascii_digit)
    }

    fn clear_buffer(&mut self) {
        self.buffer.clear();
        if self.buffer.capacity() > MAX_RETAINED_BUFFER_CAPACITY {
            self.buffer.shrink_to(INITIAL_BUFFER_CAPACITY);
        }
    }
}

impl Iterator for Parser {
    type Item = InternalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.internal_events.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::event::{MouseButton, MouseEvent, MouseEventKind};

    #[rstest]
    #[case::alt_key(b"\x1B[", b"")]
    #[case::character(b"\xC3", b"\xA9")]
    #[case::key(b"\x1B[1;5", b"A")]
    #[cfg_attr(
        feature = "bracketed-paste",
        case::paste(b"\x1B[200~on", b"e\rtwo\x1B[201~")
    )]
    fn discarded_input_is_dropped_once_it_ends(#[case] start: &[u8], #[case] end: &[u8]) {
        let mut parser = Parser::default();
        parser.advance(start, true);
        parser.discard_unfinished();
        parser.advance(end, true);
        parser.release_expired_at(Instant::now() + KEY_DELAY);
        parser.advance(b"y", false);

        let key = Event::Key(KeyEvent::from('y'));
        assert_eq!(parser.next(), Some(InternalEvent::Event(key)));
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn discarding_keeps_a_reply_that_is_still_arriving() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B]11;rgb:0/0", false);
        parser.discard_unfinished();
        parser.advance(b"/0\x07", false);

        let reply = EscapeSequence::from_bytes(b"\x1B]11;rgb:0/0/0\x07").unwrap();
        let reply = InternalEvent::Event(Event::Unknown(reply));
        assert_eq!(parser.next(), Some(reply));
    }

    #[test]
    fn flush_reports_a_lone_escape() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B", true);
        parser.flush();
        let esc = Event::Key(KeyCode::Esc.into());
        assert_eq!(parser.next(), Some(InternalEvent::Event(esc)));
        assert!(!parser.has_unfinished_sequence());
    }

    #[test]
    fn flush_reports_two_escapes_as_alt_escape() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B\x1B", true);
        parser.flush();
        let alt_esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT));
        assert_eq!(parser.next(), Some(InternalEvent::Event(alt_esc)));
        assert_eq!(parser.next(), None);
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn flush_keeps_an_unfinished_paste() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B[200~one", true);
        parser.flush();
        assert_eq!(parser.next(), None);
        assert!(parser.has_unfinished_paste());

        parser.advance(b"\rtwo\x1B[201~", true);
        let paste = Event::Paste("one\rtwo".to_string());
        assert_eq!(parser.next(), Some(InternalEvent::Event(paste)));
        assert!(!parser.has_unfinished_paste());
    }

    #[test]
    fn escape_before_a_click_in_one_read_is_kept() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B\x1B[<0;10;20M", false);

        let esc = Event::Key(KeyCode::Esc.into());
        let click = MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            9,
            19,
            KeyModifiers::NONE,
        );
        assert_eq!(parser.next(), Some(InternalEvent::Event(esc)));
        assert_eq!(parser.next(), Some(InternalEvent::Event(click.into())));
        assert_eq!(parser.next(), None);
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn escape_before_a_paste_in_one_read_is_kept() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B\x1B[200~hi\x1B[201~", false);

        let esc = Event::Key(KeyCode::Esc.into());
        let paste = Event::Paste("hi".to_string());
        assert_eq!(parser.next(), Some(InternalEvent::Event(esc)));
        assert_eq!(parser.next(), Some(InternalEvent::Event(paste)));
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn alt_escape_before_another_sequence_is_kept() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B\x1B\x1B[A", false);

        let alt_esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT);
        let up = Event::Key(KeyCode::Up.into());
        assert_eq!(parser.next(), Some(InternalEvent::Event(alt_esc.into())));
        assert_eq!(parser.next(), Some(InternalEvent::Event(up)));
        assert_eq!(parser.next(), None);
    }

    /// Input in the shapes a terminal sends it, each with the event it decodes to.
    fn corpus() -> Vec<(&'static [u8], Option<InternalEvent>)> {
        let key = |code, modifiers| {
            Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                code, modifiers,
            ))))
        };
        let mut corpus = vec![
            (&b"a"[..], key(KeyCode::Char('a'), KeyModifiers::NONE)),
            ("é".as_bytes(), key(KeyCode::Char('é'), KeyModifiers::NONE)),
            (
                "😀".as_bytes(),
                key(KeyCode::Char('😀'), KeyModifiers::NONE),
            ),
            (b"\r", key(KeyCode::Enter, KeyModifiers::NONE)),
            (b"\x1Bb", key(KeyCode::Char('b'), KeyModifiers::ALT)),
            (b"\x1B[A", key(KeyCode::Up, KeyModifiers::NONE)),
            (b"\x1BOP", key(KeyCode::F(1), KeyModifiers::NONE)),
            (b"\x1B[1;5C", key(KeyCode::Right, KeyModifiers::CONTROL)),
            (b"\x1B[3~", key(KeyCode::Delete, KeyModifiers::NONE)),
            (
                b"\x1B[97;5u",
                key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            ),
            (
                b"\x1B[<0;10;20M",
                Some(InternalEvent::Event(Event::Mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    9,
                    19,
                    KeyModifiers::NONE,
                )))),
            ),
            (b"\x1B[I", Some(InternalEvent::Event(Event::FocusGained))),
            (
                b"\x1B[12;40R",
                Some(unknown(SequenceKind::Csi, b"\x1B[12;40R", false)),
            ),
            (
                b"\x1B[1;x",
                Some(unknown(SequenceKind::Csi, b"\x1B[1;x", false)),
            ),
            (
                b"\x1B]11;rgb:0/0/0\x1B\\",
                Some(unknown(
                    SequenceKind::Osc,
                    b"\x1B]11;rgb:0/0/0\x1B\\",
                    false,
                )),
            ),
        ];
        #[cfg(feature = "bracketed-paste")]
        corpus.push((
            b"\x1B[200~pa\x1B[Aste\x1B[201~",
            Some(InternalEvent::Event(Event::Paste("pa\x1B[Aste".into()))),
        ));
        corpus.push((b"z", key(KeyCode::Char('z'), KeyModifiers::NONE)));
        corpus
    }

    fn unknown(kind: SequenceKind, bytes: &[u8], truncated: bool) -> InternalEvent {
        let sequence = EscapeSequence::new(kind, bytes.to_vec(), truncated);
        InternalEvent::Event(Event::Unknown(sequence))
    }

    fn keys(keys: &[KeyEvent]) -> Vec<InternalEvent> {
        keys.iter()
            .map(|key| InternalEvent::Event(Event::Key(*key)))
            .collect()
    }

    /// Parses `input` as separate reads, cut at `cuts`, with nothing more pending after each.
    fn read_in_pieces(input: &[u8], cuts: &[usize]) -> Vec<InternalEvent> {
        let mut parser = Parser::default();
        let mut start = 0;
        for &end in cuts.iter().chain([&input.len()]) {
            parser.advance(&input[start..end], false);
            start = end;
        }
        parser.collect()
    }

    #[test]
    fn events_do_not_depend_on_how_input_is_split_into_reads() {
        let corpus = corpus();
        let input: Vec<u8> = corpus
            .iter()
            .flat_map(|(bytes, _)| *bytes)
            .copied()
            .collect();
        let expected: Vec<_> = corpus
            .iter()
            .filter_map(|(_, event)| event.clone())
            .collect();

        // A read that ends right after the ESC that starts a sequence is a lone Esc key: the
        // bytes can't tell the two apart.
        let mut ambiguous = vec![];
        let mut start = 0;
        for (bytes, _) in &corpus {
            if bytes.len() > 1 && bytes[0] == b'\x1B' {
                ambiguous.push(start + 1);
            }
            start += bytes.len();
        }

        assert_eq!(read_in_pieces(&input, &[]), expected);
        for first in (1..input.len()).filter(|cut| !ambiguous.contains(cut)) {
            for second in (first..input.len()).filter(|cut| !ambiguous.contains(cut)) {
                assert_eq!(
                    read_in_pieces(&input, &[first, second]),
                    expected,
                    "reads cut at {first} and {second}"
                );
            }
        }
    }

    #[test]
    #[cfg(feature = "bracketed-paste")]
    fn a_large_paste_does_not_stay_allocated() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B[200~", true);
        for _ in 0..1024 {
            parser.advance(&[b'x'; 1024], true);
        }
        parser.advance(b"\x1B[201~", false);

        assert!(matches!(
            parser.next(),
            Some(InternalEvent::Event(Event::Paste(text))) if text.len() == 1024 * 1024
        ));
        assert!(parser.buffer.capacity() <= super::MAX_RETAINED_BUFFER_CAPACITY);
    }

    #[rstest]
    #[case(b"\x1B]hi", &[KeyEvent::alt(']'), 'h'.into(), 'i'.into()])]
    #[case(b"\x1B_hi", &[KeyEvent::alt('_'), 'h'.into(), 'i'.into()])]
    #[case(b"\x1BPhi", &[KeyEvent::alt('P'), 'h'.into(), 'i'.into()])]
    #[case(b"\x1BXhi", &[KeyEvent::alt('X'), 'h'.into(), 'i'.into()])]
    #[case(b"\x1B^hi", &[KeyEvent::alt('^'), 'h'.into(), 'i'.into()])]
    #[case(b"\x1B[", &[KeyEvent::alt('[')])]
    #[case(b"\x1BO", &[KeyEvent::alt('O')])]
    #[case(b"\x1B]\x03", &[KeyEvent::alt(']'), KeyEvent::ctrl('c')])]
    #[case(b"\x1B]\x1B]", &[KeyEvent::alt(']'), KeyEvent::alt(']')])]
    #[case(b"\x1B]h\x1B", &[KeyEvent::alt(']'), 'h'.into(), KeyCode::Esc.into()])]
    fn unfinished_sequence_that_is_not_a_reply_becomes_keys(
        #[case] input: &[u8],
        #[case] expected: &[KeyEvent],
    ) {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(input, false, start);
        parser.release_expired_at(start + KEY_DELAY);

        assert_eq!(parser.collect::<Vec<_>>(), keys(expected));
    }

    /// Alt+] and then a digit could be the start of a reply, so it takes longer.
    #[test]
    fn unfinished_number_becomes_keys_later() {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(b"\x1B]1", false, start);
        parser.release_expired_at(start + KEY_DELAY);
        assert_eq!(parser.next(), None);

        parser.release_expired_at(start + REPLY_DELAY);
        let expected = keys(&[KeyEvent::alt(']'), '1'.into()]);
        assert_eq!(parser.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn typing_after_alt_bracket_is_not_swallowed() {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(b"\x1B]", false, start);
        parser.release_expired_at(start + KEY_DELAY);
        parser.advance_at(b"1", false, start + KEY_DELAY);
        parser.advance_at(b"\x03", false, start + KEY_DELAY);

        let expected = keys(&[KeyEvent::alt(']'), '1'.into(), KeyEvent::ctrl('c')]);
        assert_eq!(parser.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn ctrl_c_gets_past_an_unfinished_reply() {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(b"\x1B]52;c;aGk", false, start);
        parser.advance_at(b"\x03", false, start + KEY_DELAY);

        assert_eq!(parser.next(), keys(&[KeyEvent::ctrl('c')]).pop());
        parser.advance_at(b"=\x07", false, start + KEY_DELAY);
        let reply = unknown(SequenceKind::Osc, b"\x1B]52;c;aGk=\x07", false);
        assert_eq!(parser.next(), Some(reply));
    }

    /// The contents of a reply can be chosen by another program, such as the one that set the title.
    #[rstest]
    #[case(SequenceKind::Osc, b"\x1B]lrm -rf\r\x1B[A\x1BOP\x03\x18\x1A\x1B\x1B")]
    #[case(SequenceKind::Osc, b"\x1B]52;c;rm -rf\r\x1B[A\x1B]\x1Ba")]
    #[case(SequenceKind::Dcs, b"\x1BP1$rrm -rf\r\x1B[200~x\x1B[201~")]
    #[case(SequenceKind::Dcs, b"\x1BP>|rm -rf\r\x1B[97u")]
    #[case(SequenceKind::Apc, b"\x1B_Grm -rf\r\x1B[A")]
    fn contents_of_a_reply_never_become_keys(#[case] kind: SequenceKind, #[case] input: &[u8]) {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(input, false, start);
        parser.release_expired_at(start + REPLY_DELAY);
        assert_eq!(parser.next(), Some(unknown(kind, input, true)));
        assert_eq!(parser.next(), None);

        let finished = [input, b"\x1B\\"].concat();
        parser.advance_at(&finished, false, start);
        // `ESC ESC \` still ends the string.
        assert_eq!(parser.next(), Some(unknown(kind, &finished, false)));
        assert_eq!(parser.next(), None);
    }

    /// A slow connection can split a reply anywhere, even after the `ESC`.
    #[test]
    fn split_reply_is_held_while_a_query_waits() {
        static EXPECTING: AtomicBool = AtomicBool::new(true);
        let mut parser = Parser {
            expecting_reply: &EXPECTING,
            ..Parser::default()
        };
        let mut now = Instant::now();
        let reply = b"\x1B]11;rgb:0/0/0\x1B\\";

        for (index, byte) in reply.iter().enumerate() {
            parser.advance_at(&[*byte], false, now);
            now += if index == 0 {
                KEY_DELAY / 2
            } else {
                3 * REPLY_DELAY
            };
            parser.release_expired_at(now);
        }

        let expected = unknown(SequenceKind::Osc, reply, false);
        assert_eq!(parser.collect::<Vec<_>>(), [expected]);

        let mut parser = Parser {
            expecting_reply: &EXPECTING,
            ..Parser::default()
        };
        parser.advance_at(b"\x1B", false, now);
        assert_eq!(parser.next(), None);
        parser.release_expired_at(now + KEY_DELAY);
        assert_eq!(parser.next(), keys(&[KeyCode::Esc.into()]).pop());

        parser.advance_at(b"\x1B]", false, now);
        EXPECTING.store(false, Ordering::SeqCst);
        parser.release_expired_at(now + KEY_DELAY);
        assert_eq!(parser.next(), keys(&[KeyEvent::alt(']')]).pop());
    }

    #[test]
    fn long_sequences_are_cut_to_the_limit() {
        let mut parser = Parser::default();

        parser.advance(b"\x1B]52;c;", true);
        for _ in 0..3 * 1024 {
            parser.advance(&[b'x'; 1024], true);
        }
        assert!(parser.buffer.capacity() <= 2 * MAX_STRING_LEN);
        parser.advance(b"\x07a", false);

        let Some(InternalEvent::Event(Event::Unknown(sequence))) = parser.next() else {
            panic!("expected a sequence");
        };
        assert!(sequence.is_truncated());
        assert_eq!(sequence.as_bytes().len(), MAX_STRING_LEN);
        assert_eq!(parser.next(), keys(&['a'.into()]).pop());
    }

    #[test]
    fn unfinished_control_sequence_is_not_typed() {
        let mut parser = Parser::default();
        let start = Instant::now();

        parser.advance_at(b"\x1B[?62;4", false, start);
        parser.release_expired_at(start + KEY_DELAY);
        assert_eq!(parser.next(), None);
        parser.release_expired_at(start + REPLY_DELAY);

        let expected = unknown(SequenceKind::Csi, b"\x1B[?62;4", true);
        assert_eq!(parser.next(), Some(expected));
    }
}
