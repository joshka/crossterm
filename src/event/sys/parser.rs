use std::collections::VecDeque;

use crate::event::{internal::InternalEvent, sys::parse::parse_event};

//
// Following `Parser` structure exists for two reasons:
//
//  * mimic anes Parser interface
//  * move the advancing, parsing, ... stuff out of the `try_read` method
//
#[derive(Debug)]
pub(crate) struct Parser {
    buffer: Vec<u8>,
    internal_events: VecDeque<InternalEvent>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            // This buffer is used for -> 1 <- ANSI escape sequence. Are we
            // aware of any ANSI escape sequence that is bigger? Can we make
            // it smaller?
            //
            // Probably not worth spending more time on this as "there's a plan"
            // to use the anes crate parser.
            buffer: Vec::with_capacity(256),
            // TTY_BUFFER_SIZE is 1_024 bytes. How many ANSI escape sequences can
            // fit? What is an average sequence length? Let's guess here
            // and say that the average ANSI escape sequence length is 8 bytes. Thus
            // the buffer size should be 1024/8=128 to avoid additional allocations
            // when processing large amounts of data.
            //
            // There's no need to make it bigger, because when you look at the `try_read`
            // method implementation, all events are consumed before the next TTY_BUFFER
            // is processed -> events pushed.
            internal_events: VecDeque::with_capacity(128),
        }
    }
}

impl Parser {
    pub(crate) fn advance(&mut self, buffer: &[u8], more: bool) {
        for (idx, byte) in buffer.iter().enumerate() {
            let more = idx + 1 < buffer.len() || more;

            self.buffer.push(*byte);
            self.parse_buffer(more);
        }
    }

    fn parse_buffer(&mut self, more: bool) {
        match parse_event(&self.buffer, more) {
            Ok(Some(ie)) => {
                self.internal_events.push_back(ie);
                self.buffer.clear();
            }
            Ok(None) => {
                // Event can't be parsed, because we don't have enough bytes for
                // the current sequence. Keep the buffer and process next bytes.
            }
            Err(_) => {
                // Event can't be parsed (not enough parameters, parameter is not a number,
                // ...). Clear the buffer and continue with another
                // sequence.
                self.buffer.clear();
            }
        }
    }

    /// Parses what is buffered as if no more input follows, which turns a lone `ESC` into the
    /// Escape key.
    ///
    /// A longer unfinished sequence, such as a paste still arriving, stays buffered.
    #[cfg(any(windows, test))]
    pub(crate) fn flush(&mut self) {
        self.parse_buffer(false);
    }

    /// Whether the start of a sequence is buffered.
    #[cfg(any(windows, test))]
    pub(crate) fn has_unfinished_sequence(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// Whether the start of a paste is buffered, but not its end.
    #[cfg(any(windows, all(test, feature = "bracketed-paste")))]
    pub(crate) fn has_unfinished_paste(&self) -> bool {
        self.buffer.starts_with(b"\x1B[200~")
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
    use crate::event::{Event, KeyCode, internal::InternalEvent};

    use super::Parser;

    fn key(code: KeyCode) -> InternalEvent {
        InternalEvent::Event(Event::Key(code.into()))
    }

    fn drain(parser: &mut Parser) -> Vec<InternalEvent> {
        parser.by_ref().collect()
    }

    #[test]
    fn empty_parser_yields_nothing() {
        let mut parser = Parser::default();
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn multiple_events_in_one_chunk_are_queued_in_order() {
        let mut parser = Parser::default();
        parser.advance(b"ab\x1B[A", false);
        assert_eq!(
            drain(&mut parser),
            vec![
                key(KeyCode::Char('a')),
                key(KeyCode::Char('b')),
                key(KeyCode::Up)
            ]
        );
    }

    #[test]
    fn sequence_split_across_reads_is_reassembled() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B[", true);
        assert_eq!(parser.next(), None);
        parser.advance(b"A", false);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Up)]);
    }

    #[test]
    fn utf8_char_split_across_reads_is_reassembled() {
        let mut parser = Parser::default();
        parser.advance(&"é".as_bytes()[..1], true);
        assert_eq!(parser.next(), None);
        parser.advance(&"é".as_bytes()[1..], false);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Char('é'))]);
    }

    #[test]
    fn lone_esc_at_end_of_input_is_esc_key() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B", false);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Esc)]);
    }

    #[test]
    fn lone_esc_with_more_pending_waits_for_next_read() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B", true);
        assert_eq!(parser.next(), None);
        parser.advance(b"[B", false);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Down)]);
    }

    #[test]
    fn flush_turns_a_lone_esc_into_the_escape_key() {
        let mut parser = Parser::default();
        parser.advance(b"\x1B", true);
        parser.flush();
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Esc)]);
        assert!(!parser.has_unfinished_sequence());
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
        let paste = InternalEvent::Event(Event::Paste("one\rtwo".to_string()));
        assert_eq!(drain(&mut parser), vec![paste]);
        assert!(!parser.has_unfinished_paste());
    }

    #[test]
    fn parse_error_discards_sequence_and_recovers() {
        let mut parser = Parser::default();
        // Unknown finished DEC-private CSI is an error (#1104); the following key must survive.
        parser.advance(b"\x1B[?1;2$yq", false);
        assert_eq!(drain(&mut parser), vec![key(KeyCode::Char('q'))]);
    }
}
