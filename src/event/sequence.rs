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
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    pub(crate) fn new(kind: SequenceKind, bytes: Vec<u8>, truncated: bool) -> Self {
        EscapeSequence {
            kind,
            bytes,
            truncated,
        }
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
