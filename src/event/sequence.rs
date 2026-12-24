//! Escape sequences that crossterm has no event for.

/// An escape sequence that the terminal sent and crossterm has no event for.
///
/// This is how replies to queries, and reports from protocols that crossterm doesn't know, reach an
/// app: write the request to the terminal, then look for [`Event::Unknown`] among the events.
///
/// ```no_run
/// use crossterm::event::{Event, SequenceKind, read};
///
/// // Reply to `ESC ] 11 ; ? ESC \`, which asks for the background color.
/// if let Event::Unknown(sequence) = read()? {
///     if sequence.kind() == SequenceKind::Osc {
///         if let Some(color) = sequence.payload().strip_prefix(b"11;") {
///             println!("{}", String::from_utf8_lossy(color));
///         }
///     }
/// }
/// # std::io::Result::Ok(())
/// ```
///
/// Don't trust the contents. Some replies repeat text that another program chose, such as a window
/// title.
///
/// Only sent on Unix. The Windows console API doesn't pass on escape sequences.
///
/// [`Event::Unknown`]: crate::event::Event::Unknown
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EscapeSequence {
    kind: SequenceKind,
    bytes: Vec<u8>,
    truncated: bool,
}

/// The kind of an [`EscapeSequence`], which its first two bytes give.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SequenceKind {
    /// Control Sequence Introducer, `ESC [`, such as a device attributes reply.
    Csi,
    /// Single Shift 3, `ESC O`.
    Ss3,
    /// Operating System Command, `ESC ]`, such as a color reply.
    Osc,
    /// Device Control String, `ESC P`, such as a terminal version reply.
    Dcs,
    /// Application Program Command, `ESC _`, such as a kitty graphics reply.
    Apc,
    /// Privacy Message, `ESC ^`.
    Pm,
    /// Start Of String, `ESC X`.
    Sos,
}

impl EscapeSequence {
    pub(crate) fn new(kind: SequenceKind, bytes: Vec<u8>, truncated: bool) -> Self {
        EscapeSequence {
            kind,
            bytes,
            truncated,
        }
    }

    /// Creates a sequence from its bytes, for example to test a [`Query`](crate::query::Query).
    ///
    /// Returns `None` unless `bytes` are one whole sequence, with the terminator of a string.
    ///
    /// ```
    /// use crossterm::{
    ///     event::EscapeSequence,
    ///     query::{CursorPosition, Query},
    /// };
    ///
    /// let reply = EscapeSequence::from_bytes(b"\x1B[20;10R").unwrap();
    /// assert_eq!(CursorPosition.parse(&reply), Some((9, 19)));
    /// ```
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (kind, rest) = match bytes {
            [0x1B, b'[', rest @ ..] => (SequenceKind::Csi, rest),
            [0x1B, b'O', rest @ ..] => (SequenceKind::Ss3, rest),
            [0x1B, b']', rest @ ..] => (SequenceKind::Osc, rest),
            [0x1B, b'P', rest @ ..] => (SequenceKind::Dcs, rest),
            [0x1B, b'_', rest @ ..] => (SequenceKind::Apc, rest),
            [0x1B, b'^', rest @ ..] => (SequenceKind::Pm, rest),
            [0x1B, b'X', rest @ ..] => (SequenceKind::Sos, rest),
            _ => return None,
        };
        let is_whole = match (kind, rest) {
            (SequenceKind::Csi | SequenceKind::Ss3, [params @ .., 0x40..=0x7E]) => {
                params.iter().all(|byte| (0x20..=0x3F).contains(byte))
            }
            (SequenceKind::Csi | SequenceKind::Ss3, _) => false,
            (SequenceKind::Osc, [contents @ .., 0x07]) => !contents.contains(&0x1B),
            (_, [contents @ .., 0x1B, b'\\']) => !contents.contains(&0x1B),
            _ => false,
        };
        is_whole.then(|| Self::new(kind, bytes.to_vec(), false))
    }

    /// The kind of sequence.
    pub fn kind(&self) -> SequenceKind {
        self.kind
    }

    /// All the bytes, from the first `ESC` to the end of the sequence.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The bytes after the two that start the sequence, without the terminator of a string.
    ///
    /// A CSI or SS3 sequence keeps its last byte, because that is part of its meaning.
    pub fn payload(&self) -> &[u8] {
        let payload = self.bytes.get(2..).unwrap_or_default();
        if self.truncated || matches!(self.kind, SequenceKind::Csi | SequenceKind::Ss3) {
            return payload;
        }
        payload
            .strip_suffix(b"\x1B\\")
            .or_else(|| payload.strip_suffix(b"\x07"))
            .or_else(|| payload.strip_suffix(b"\x9C"))
            .unwrap_or(payload)
    }

    /// Whether the end is missing, because the sequence was too long or its end never arrived.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(b"\x1B[?2031;2$y", SequenceKind::Csi, b"?2031;2$y")]
    #[case(b"\x1BOP", SequenceKind::Ss3, b"P")]
    #[case(b"\x1B]11;rgb:1/2/3\x07", SequenceKind::Osc, b"11;rgb:1/2/3")]
    #[case(b"\x1BP>|kitty\x1B\\", SequenceKind::Dcs, b">|kitty")]
    fn from_bytes_accepts_whole_sequences(
        #[case] bytes: &[u8],
        #[case] kind: SequenceKind,
        #[case] payload: &[u8],
    ) {
        let sequence = EscapeSequence::from_bytes(bytes).unwrap();
        assert_eq!(sequence.kind(), kind);
        assert_eq!(sequence.payload(), payload);
        assert_eq!(sequence.as_bytes(), bytes);
    }

    #[rstest]
    #[case::text(b"a")]
    #[case::unfinished_csi(b"\x1B[?2031")]
    #[case::unfinished_string(b"\x1B]11;rgb:1/2/3")]
    #[case::two_sequences(b"\x1B[1;1R\x1B[1;1R")]
    #[case::two_strings(b"\x1B]10;a\x1B\\\x1B]11;b\x1B\\")]
    #[case::text_after_sequence(b"\x1B[1;1Rx")]
    fn from_bytes_rejects_anything_else(#[case] bytes: &[u8]) {
        assert_eq!(EscapeSequence::from_bytes(bytes), None);
    }
}
