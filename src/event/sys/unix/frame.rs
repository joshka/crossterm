//! Escape-sequence framing for Unix input.
//!
//! The [`Framer`] finds where an escape sequence ends without interpreting it. It follows the
//! ECMA-48 / DEC VT500 grammar:
//!
//! - **CSI** `ESC [` parameter bytes (`0x30..=0x3F`, which includes the private intros
//!   `< = > ?`), intermediate bytes (`0x20..=0x2F`), then one final byte (`0x40..=0x7E`).
//! - **SS3** `ESC O`, optional parameter bytes, then one final byte.
//! - **OSC** `ESC ]`, **DCS** `ESC P`, **APC** `ESC _`, **PM** `ESC ^` and **SOS** `ESC X`
//!   strings, terminated by ST (`ESC \` or the C1 byte `0x9C`). OSC may also end with BEL
//!   (`0x07`), as xterm allows.
//!
//! Input also carries three shapes that do not follow the grammar, so the framer knows them:
//!
//! - X10 mouse reports, `ESC [ M` followed by three raw bytes.
//! - Linux console function keys, `ESC [ [` followed by one byte.
//! - Bracketed paste, `ESC [ 200 ~` up to `ESC [ 201 ~` (only with the `bracketed-paste`
//!   feature).
//!
//! The framer takes one byte at a time and keeps no copy of the input, so the cost per byte
//! is constant however long the sequence gets. The caller decides how much of the sequence to
//! keep.
//!
//! Unlike a terminal emulator, which executes C0 controls found inside a CSI, the framer treats
//! them as cutting the sequence short and hands them back. In input, a control byte inside a CSI
//! almost always means a key press, such as Alt+[ followed by Enter, read in one go. Strings keep
//! them, including CAN and SUB, so that the contents of a reply can't end it and become keys.
//!
//! The framer never decides when to give up on an incomplete sequence. The caller does: a
//! [`Step::Pending`] sequence whose rest never arrives is the caller's to release.
//!
//! The raw C1 introducers (`0x9B` for CSI and so on) are not recognised. Terminals send 7-bit
//! sequences in UTF-8 mode, and those bytes are UTF-8 continuation bytes. Inside a string,
//! `0x9C` ends the sequence only where it cannot be part of a UTF-8 character.

/// The kind of sequence the framer has found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    /// Control Sequence Introducer, `ESC [`.
    Csi,
    /// Single Shift 3, `ESC O`.
    Ss3,
    /// Operating System Command, `ESC ]`.
    Osc,
    /// Device Control String, `ESC P`.
    Dcs,
    /// Application Program Command, `ESC _`.
    Apc,
    /// Privacy Message, `ESC ^`.
    Pm,
    /// Start Of String, `ESC X`.
    Sos,
    /// X10 mouse report, `ESC [ M Cb Cx Cy`.
    X10Mouse,
    /// Linux console function key, `ESC [ [ A`..`ESC [ [ E`.
    LinuxFunctionKey,
    /// Bracketed paste, `ESC [ 200 ~ ... ESC [ 201 ~`.
    #[cfg(feature = "bracketed-paste")]
    BracketedPaste,
}

impl Kind {
    /// Returns true for the string kinds: OSC, DCS, APC, PM and SOS.
    pub(crate) fn is_string(self) -> bool {
        matches!(
            self,
            Kind::Osc | Kind::Dcs | Kind::Apc | Kind::Pm | Kind::Sos
        )
    }
}

/// What the framer made of the byte it was just given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The byte belongs to the sequence. Feed the next byte.
    Pending,
    /// The byte ends a sequence of this kind.
    Complete(Kind),
    /// The sequence was cut short. The last `replay` bytes fed (1 or 2) are not part of it and
    /// must be parsed again from scratch. The bytes before them are the start of a sequence
    /// that will not complete, which the caller can replay as keys.
    Aborted { replay: usize },
    /// The bytes fed so far are not the start of a sequence this framer handles, for
    /// example `ESC a`.
    NotASequence,
}

/// Bytes that end a CSI parameter list of exactly `200`, which opens a bracketed paste.
#[cfg(feature = "bracketed-paste")]
const PASTE_START_PARAMS: &[u8] = b"200";
/// Bytes that end a bracketed paste.
#[cfg(feature = "bracketed-paste")]
const PASTE_END: &[u8] = b"\x1B[201~";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Nothing fed yet. Expecting `ESC`.
    Start,
    /// After `ESC`.
    Escape,
    /// After `ESC [`, before any other byte.
    CsiFirst,
    /// Inside a CSI.
    Csi {
        /// Whether an intermediate byte has been seen.
        intermediate: bool,
        /// Whether this is an SGR mouse report, `ESC [ <`, which only `M` or `m` ends. Some
        /// terminals send `NaN` as a coordinate.
        mouse: bool,
        /// How many bytes of [`PASTE_START_PARAMS`] the parameters have matched so far, or
        /// `u8::MAX` once they cannot match.
        #[cfg(feature = "bracketed-paste")]
        paste: u8,
    },
    /// After `ESC [ [`.
    LinuxFunctionKey,
    /// After `ESC [ M`, waiting for this many raw bytes.
    X10Mouse(u8),
    /// After `ESC O`.
    Ss3,
    /// Inside a string sequence.
    String {
        kind: Kind,
        /// Whether the previous byte was an `ESC` that may start ST.
        escape: bool,
        /// How many UTF-8 continuation bytes the current character still needs.
        utf8_pending: u8,
    },
    /// Inside a bracketed paste. Holds how many bytes of [`PASTE_END`] have matched.
    #[cfg(feature = "bracketed-paste")]
    Paste(u8),
    /// A sequence has finished, been aborted or been rejected. Call [`Framer::reset`].
    Done,
}

/// Finds the end of one escape sequence, one byte at a time.
#[derive(Debug, Clone)]
pub(crate) struct Framer {
    state: State,
    len: usize,
    kind: Option<Kind>,
}

impl Default for Framer {
    fn default() -> Self {
        Framer {
            state: State::Start,
            len: 0,
            kind: None,
        }
    }
}

impl Framer {
    /// Forgets the current sequence so the framer can start on the next one.
    pub(crate) fn reset(&mut self) {
        *self = Framer::default();
    }

    /// Returns the number of bytes fed since the last reset.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns the kind of the sequence in progress, once the introducer has been seen.
    pub(crate) fn kind(&self) -> Option<Kind> {
        self.kind
    }

    /// Carries on with a string after [`Step::Aborted`], as if its contents could hold an `ESC`.
    pub(crate) fn resume_string(&mut self, kind: Kind, last: u8) {
        self.state = State::String {
            kind,
            escape: last == 0x1B,
            utf8_pending: 0,
        };
    }

    /// Feeds one byte. The first byte after a reset must be `ESC`.
    pub(crate) fn push(&mut self, byte: u8) -> Step {
        self.len += 1;
        let step = self.step(byte);
        match step {
            Step::Pending => {}
            Step::Complete(kind) => {
                self.kind = Some(kind);
                self.state = State::Done;
            }
            Step::Aborted { .. } | Step::NotASequence => self.state = State::Done,
        }
        step
    }

    fn start(&mut self, kind: Kind, state: State) -> Step {
        self.kind = Some(kind);
        self.state = state;
        Step::Pending
    }

    fn step(&mut self, byte: u8) -> Step {
        match self.state {
            State::Start => {
                if byte == 0x1B {
                    self.state = State::Escape;
                    Step::Pending
                } else {
                    Step::NotASequence
                }
            }
            State::Escape => match byte {
                b'[' => self.start(Kind::Csi, State::CsiFirst),
                b'O' => self.start(Kind::Ss3, State::Ss3),
                b']' | b'P' | b'_' | b'^' | b'X' => {
                    let kind = match byte {
                        b']' => Kind::Osc,
                        b'P' => Kind::Dcs,
                        b'_' => Kind::Apc,
                        b'^' => Kind::Pm,
                        _ => Kind::Sos,
                    };
                    self.start(
                        kind,
                        State::String {
                            kind,
                            escape: false,
                            utf8_pending: 0,
                        },
                    )
                }
                _ => Step::NotASequence,
            },
            State::CsiFirst => match byte {
                b'[' => self.start(Kind::LinuxFunctionKey, State::LinuxFunctionKey),
                b'M' => self.start(Kind::X10Mouse, State::X10Mouse(3)),
                _ => {
                    self.state = State::Csi {
                        intermediate: false,
                        mouse: byte == b'<',
                        #[cfg(feature = "bracketed-paste")]
                        paste: 0,
                    };
                    self.step(byte)
                }
            },
            State::Csi {
                intermediate,
                mouse,
                #[cfg(feature = "bracketed-paste")]
                paste,
            } => match byte {
                0x40..=0x7E if mouse && !matches!(byte, b'M' | b'm') => Step::Pending,
                // Parameter bytes. A parameter after an intermediate is malformed, but DEC
                // terminals still read on to the final byte, and so do we. The recogniser
                // rejects the sequence.
                0x30..=0x3F => {
                    self.state = State::Csi {
                        intermediate,
                        mouse,
                        #[cfg(feature = "bracketed-paste")]
                        paste: match PASTE_START_PARAMS.get(usize::from(paste)) {
                            Some(&expected) if expected == byte && !intermediate => paste + 1,
                            _ => u8::MAX,
                        },
                    };
                    Step::Pending
                }
                0x20..=0x2F => {
                    self.state = State::Csi {
                        intermediate: true,
                        mouse,
                        #[cfg(feature = "bracketed-paste")]
                        paste: u8::MAX,
                    };
                    Step::Pending
                }
                0x40..=0x7E => {
                    #[cfg(feature = "bracketed-paste")]
                    if byte == b'~' && usize::from(paste) == PASTE_START_PARAMS.len() {
                        return self.start(Kind::BracketedPaste, State::Paste(0));
                    }
                    Step::Complete(Kind::Csi)
                }
                0x7F => Step::Pending,
                _ => Step::Aborted { replay: 1 },
            },
            State::LinuxFunctionKey => match byte {
                0x40..=0x7E => Step::Complete(Kind::LinuxFunctionKey),
                _ => Step::Aborted { replay: 1 },
            },
            State::X10Mouse(remaining) => {
                if remaining == 1 {
                    Step::Complete(Kind::X10Mouse)
                } else {
                    self.state = State::X10Mouse(remaining - 1);
                    Step::Pending
                }
            }
            State::Ss3 => match byte {
                0x30..=0x3F => Step::Pending,
                0x40..=0x7E => Step::Complete(Kind::Ss3),
                _ => Step::Aborted { replay: 1 },
            },
            State::String {
                kind,
                escape,
                utf8_pending,
            } => {
                if escape {
                    return if byte == b'\\' {
                        Step::Complete(kind)
                    } else {
                        // ESC followed by anything but `\` starts a new sequence.
                        Step::Aborted { replay: 2 }
                    };
                }
                let utf8_pending = match byte {
                    0x1B => {
                        self.state = State::String {
                            kind,
                            escape: true,
                            utf8_pending: 0,
                        };
                        return Step::Pending;
                    }
                    0x07 if kind == Kind::Osc => return Step::Complete(kind),
                    0x9C if utf8_pending == 0 => return Step::Complete(kind),
                    0x80..=0xBF => utf8_pending.saturating_sub(1),
                    0xC2..=0xDF => 1,
                    0xE0..=0xEF => 2,
                    0xF0..=0xF4 => 3,
                    _ => 0,
                };
                self.state = State::String {
                    kind,
                    escape: false,
                    utf8_pending,
                };
                Step::Pending
            }
            #[cfg(feature = "bracketed-paste")]
            State::Paste(matched) => {
                let matched = if PASTE_END[usize::from(matched)] == byte {
                    matched + 1
                } else if byte == PASTE_END[0] {
                    1
                } else {
                    0
                };
                if usize::from(matched) == PASTE_END.len() {
                    Step::Complete(Kind::BracketedPaste)
                } else {
                    self.state = State::Paste(matched);
                    Step::Pending
                }
            }
            State::Done => Step::NotASequence,
        }
    }
}

#[cfg(test)]
/// The result of framing a whole buffer with [`frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framed {
    /// The buffer is the start of a sequence that has not ended yet.
    Pending,
    /// The first `len` bytes of the buffer are a complete sequence.
    Complete { kind: Kind, len: usize },
    /// The sequence was cut short after `len` bytes. The bytes from `len` onwards must be
    /// parsed again.
    Aborted { len: usize },
    /// The buffer does not start with a sequence this framer handles.
    NotASequence,
}

#[cfg(test)]
/// Frames the sequence at the start of `buffer`, which must start with `ESC`.
///
/// This scans from the start on every call. Streaming callers should keep a [`Framer`] and
/// feed it one byte at a time instead.
pub(crate) fn frame(buffer: &[u8]) -> Framed {
    let mut framer = Framer::default();
    for &byte in buffer {
        match framer.push(byte) {
            Step::Pending => {}
            Step::Complete(kind) => {
                return Framed::Complete {
                    kind,
                    len: framer.len(),
                };
            }
            Step::Aborted { replay } => {
                return Framed::Aborted {
                    len: framer.len() - replay,
                };
            }
            Step::NotASequence => return Framed::NotASequence,
        }
    }
    Framed::Pending
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(kind: Kind, len: usize) -> Framed {
        Framed::Complete { kind, len }
    }

    #[test]
    fn csi_with_any_intro() {
        assert_eq!(frame(b"\x1B[A"), complete(Kind::Csi, 3));
        assert_eq!(frame(b"\x1B[1;5A"), complete(Kind::Csi, 6));
        assert_eq!(frame(b"\x1B[?62;22c"), complete(Kind::Csi, 9));
        assert_eq!(frame(b"\x1B[>1;4000;29c"), complete(Kind::Csi, 13));
        assert_eq!(frame(b"\x1B[=1u"), complete(Kind::Csi, 5));
        assert_eq!(frame(b"\x1B[<0;10;20M"), complete(Kind::Csi, 11));
        assert_eq!(frame(b"\x1B[?2026;2$y"), complete(Kind::Csi, 11));
        assert_eq!(frame(b"\x1B[ q"), complete(Kind::Csi, 4));
    }

    #[test]
    fn csi_stops_at_the_first_final_byte() {
        assert_eq!(frame(b"\x1B[Ax"), complete(Kind::Csi, 3));
        assert_eq!(frame(b"\x1B[1;2Rabc"), complete(Kind::Csi, 6));
    }

    #[test]
    fn csi_waits_for_final_byte() {
        assert_eq!(frame(b"\x1B"), Framed::Pending);
        assert_eq!(frame(b"\x1B["), Framed::Pending);
        assert_eq!(frame(b"\x1B[>1;4000;29"), Framed::Pending);
        assert_eq!(frame(b"\x1B[?2026;2$"), Framed::Pending);
    }

    #[test]
    fn csi_ignores_del() {
        assert_eq!(frame(b"\x1B[1\x7F;5A"), complete(Kind::Csi, 7));
    }

    #[test]
    fn malformed_csi_still_runs_to_its_final_byte() {
        // A parameter byte after an intermediate byte.
        assert_eq!(frame(b"\x1B[1$2y"), complete(Kind::Csi, 6));
    }

    #[test]
    fn csi_is_cut_short_by_escape_and_controls() {
        // ESC starts a new sequence, which must be parsed again.
        assert_eq!(frame(b"\x1B[1;\x1B[A"), Framed::Aborted { len: 4 });
        // A C0 control is handed back.
        assert_eq!(frame(b"\x1B[1\r"), Framed::Aborted { len: 3 });
        // So are CAN and SUB, which are Ctrl+X and Ctrl+Z in input.
        assert_eq!(frame(b"\x1B[1\x18"), Framed::Aborted { len: 3 });
        assert_eq!(frame(b"\x1B[1\x1A"), Framed::Aborted { len: 3 });
        // Bytes above 0x7E are handed back.
        assert_eq!(frame("\x1B[1é".as_bytes()), Framed::Aborted { len: 3 });
    }

    #[test]
    fn sgr_mouse_with_letters_in_its_coordinates() {
        assert_eq!(frame(b"\x1B[<16;NaN;NaNM"), complete(Kind::Csi, 14));
        assert_eq!(frame(b"\x1B[<16;NaN;NaNm"), complete(Kind::Csi, 14));
    }

    #[test]
    fn ss3() {
        assert_eq!(frame(b"\x1BOA"), complete(Kind::Ss3, 3));
        assert_eq!(frame(b"\x1BOP"), complete(Kind::Ss3, 3));
        assert_eq!(frame(b"\x1BO5P"), complete(Kind::Ss3, 4));
        assert_eq!(frame(b"\x1BO"), Framed::Pending);
        assert_eq!(frame(b"\x1BO\r"), Framed::Aborted { len: 2 });
    }

    #[test]
    fn x10_mouse_takes_three_raw_bytes() {
        assert_eq!(frame(b"\x1B[M"), Framed::Pending);
        assert_eq!(frame(b"\x1B[M !"), Framed::Pending);
        assert_eq!(frame(b"\x1B[M !!"), complete(Kind::X10Mouse, 6));
        // The raw bytes may look like anything, including a final byte or ESC.
        assert_eq!(frame(b"\x1B[M\x1B\xFF~"), complete(Kind::X10Mouse, 6));
    }

    #[test]
    fn linux_function_key() {
        assert_eq!(frame(b"\x1B[[A"), complete(Kind::LinuxFunctionKey, 4));
        assert_eq!(frame(b"\x1B[["), Framed::Pending);
        assert_eq!(frame(b"\x1B[[\r"), Framed::Aborted { len: 3 });
    }

    #[test]
    fn strings_end_with_st() {
        assert_eq!(
            frame(b"\x1B]11;rgb:0000/0000/0000\x1B\\"),
            complete(Kind::Osc, 25)
        );
        assert_eq!(
            frame(b"\x1BP>|kitty(0.36.4)\x1B\\"),
            complete(Kind::Dcs, 19)
        );
        assert_eq!(frame(b"\x1B_Gi=31;OK\x1B\\"), complete(Kind::Apc, 12));
        assert_eq!(frame(b"\x1B^privacy\x1B\\"), complete(Kind::Pm, 11));
        assert_eq!(frame(b"\x1BXstring\x1B\\"), complete(Kind::Sos, 10));
    }

    #[test]
    fn only_osc_ends_with_bel() {
        assert_eq!(
            frame(b"\x1B]10;rgb:ffff/ffff/ffff\x07"),
            complete(Kind::Osc, 24)
        );
        assert_eq!(frame(b"\x1BPx\x07"), Framed::Pending);
        assert_eq!(frame(b"\x1B_x\x07"), Framed::Pending);
    }

    #[test]
    fn strings_end_with_c1_st_outside_utf8() {
        assert_eq!(frame(b"\x1B]11;x\x9C"), complete(Kind::Osc, 7));
        assert_eq!(frame(b"\x1BPx\x9C"), complete(Kind::Dcs, 4));
        // U+011C is C4 9C. The 9C is part of the character, not ST.
        assert_eq!(frame("\x1B]2;Ĝ".as_bytes()), Framed::Pending);
        assert_eq!(frame("\x1B]2;Ĝ\x07".as_bytes()), complete(Kind::Osc, 7));
        // A four-byte character whose last byte is 9C.
        assert_eq!(
            frame(b"\x1B]2;\xF0\x9F\x98\x9C\x9C"),
            complete(Kind::Osc, 9)
        );
    }

    #[test]
    fn strings_are_cut_short_by_escape() {
        // ESC not followed by `\` starts a new sequence: both bytes are parsed again.
        assert_eq!(frame(b"\x1B]11;rgb\x1B[A"), Framed::Aborted { len: 8 });
        assert_eq!(frame(b"\x1B]11;rgb\x1B\x1B"), Framed::Aborted { len: 8 });
    }

    #[test]
    fn strings_keep_other_controls() {
        assert_eq!(frame(b"\x1B]52;c;a\r\nb\x07"), complete(Kind::Osc, 12));
        assert_eq!(frame(b"\x1B]2;\x18\x1A\x07"), complete(Kind::Osc, 7));
    }

    #[test]
    fn strings_wait_for_terminator() {
        assert_eq!(frame(b"\x1B]"), Framed::Pending);
        assert_eq!(frame(b"\x1B]11;rgb:0000/0000/0000"), Framed::Pending);
        assert_eq!(frame(b"\x1B]11;rgb:0000/0000/0000\x1B"), Framed::Pending);
    }

    #[test]
    fn other_escapes_are_not_sequences() {
        assert_eq!(frame(b"\x1Ba"), Framed::NotASequence);
        assert_eq!(frame(b"\x1B\x1B"), Framed::NotASequence);
        assert_eq!(frame(b"\x1B\r"), Framed::NotASequence);
        assert_eq!(frame(b"a"), Framed::NotASequence);
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn bracketed_paste() {
        assert_eq!(frame(b"\x1B[200~"), Framed::Pending);
        assert_eq!(frame(b"\x1B[200~abc"), Framed::Pending);
        assert_eq!(
            frame(b"\x1B[200~abc\x1B[201~"),
            complete(Kind::BracketedPaste, 15)
        );
        // Escape sequences inside the paste are paste content.
        assert_eq!(
            frame(b"\x1B[200~\x1B[A\x1B\x1B[201~"),
            complete(Kind::BracketedPaste, 16)
        );
        // A near-miss of the end marker.
        assert_eq!(
            frame(b"\x1B[200~\x1B[20\x1B[201~"),
            complete(Kind::BracketedPaste, 16)
        );
        // Parameters other than exactly 200 are a plain CSI.
        assert_eq!(frame(b"\x1B[2000~"), complete(Kind::Csi, 7));
        assert_eq!(frame(b"\x1B[20~"), complete(Kind::Csi, 5));
        assert_eq!(frame(b"\x1B[?200~"), complete(Kind::Csi, 7));
        assert_eq!(frame(b"\x1B[200$~"), complete(Kind::Csi, 7));
    }

    #[cfg(not(feature = "bracketed-paste"))]
    #[test]
    fn bracketed_paste_start_is_a_plain_csi_without_the_feature() {
        assert_eq!(frame(b"\x1B[200~"), complete(Kind::Csi, 6));
    }

    #[test]
    fn streaming_reports_kind_and_length() {
        let mut framer = Framer::default();
        for &byte in b"\x1B]11;x" {
            assert_eq!(framer.push(byte), Step::Pending);
        }
        assert_eq!(framer.kind(), Some(Kind::Osc));
        assert_eq!(framer.len(), 6);
        assert_eq!(framer.push(0x07), Step::Complete(Kind::Osc));
        framer.reset();
        assert_eq!(framer.kind(), None);
        assert_eq!(framer.len(), 0);
    }
}
