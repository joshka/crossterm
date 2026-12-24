//! [OSC 7501] program-status reports (protocol revision 0.4).
//!
//! Each report replaces its record completely, so repeat metadata such as `app` on every update.
//! Records belong to the terminal rather than the screen and survive alternate-screen switches.
//!
//! The terminal discards working and blocked records when the process exits or the shell next
//! prompts, but keeps done and error records until they are replaced or cleared. Report
//! [`Idle`] on cancellation and [`Done`] or [`Error`] before exiting; nothing is emitted
//! automatically.
//!
//! Executing a command only writes the report. It does not mean the terminal (or a multiplexer in
//! between) understood it. Ask with [`ProgramStatusSupport`]. Commands return
//! [`std::io::ErrorKind::Unsupported`] on the legacy Windows API.
//!
//! [`Idle`]: crate::program_status::ProgramState::Idle
//! [`Done`]: crate::program_status::ProgramState::Done
//! [`Error`]: crate::program_status::ProgramState::Error
//! [OSC 7501]: https://www.superlogical.com/rex/docs/build/program-status

use std::fmt;

use base64::prelude::{BASE64_STANDARD, Engine};

use crate::{
    Command,
    event::{EscapeSequence, SequenceKind},
    impl_display,
    query::Query,
};

/// The state reported by a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProgramState {
    /// Waiting for the user's next instruction.
    Idle,
    /// Running, optionally with progress.
    Working,
    /// Finished; the record survives process exit and shell prompts.
    Done,
    /// Waiting for user action, optionally with a reason and progress.
    Blocked,
    /// Failed and stopped; the record survives process exit and shell prompts.
    Error,
    /// Remove the addressed record and its descendants; without an id, remove all records.
    Clear,
}

impl ProgramState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

/// The action needed to unblock a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlockedKind {
    /// Approval to perform an action.
    Permission,
    /// An answer to a question.
    Question,
    /// Authentication or credentials.
    Auth,
}

impl BlockedKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

/// An invalid program-status field. Invalid values are rejected, never truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramStatusError(&'static str);

impl fmt::Display for ProgramStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid program-status field: {}", self.0)
    }
}

impl std::error::Error for ProgramStatusError {}

/// A command that emits a validated, complete OSC 7501 program-status report.
///
/// Omitted fields are removed from the terminal's record when this report is applied. An absent
/// id addresses the root record. Child records inherit `app` from the nearest ancestor with one.
/// Commands must be executed or queued for execution; constructing a command emits nothing.
/// Validation happens during construction, before any bytes are written.
///
/// ```no_run
/// use crossterm::ExecutableCommand;
/// use crossterm::program_status::{BlockedKind, ProgramState, SetProgramStatus};
///
/// let status = SetProgramStatus::new(ProgramState::Blocked)
///     .with_app("deploy")?
///     .with_id("eu-west/production")?
///     .with_kind(BlockedKind::Permission)?
///     .with_message("Approve deployment?")?;
/// std::io::stdout().execute(status)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetProgramStatus<'a> {
    state: ProgramState,
    id: Option<&'a str>,
    app: Option<&'a str>,
    title: Option<&'a str>,
    message: Option<&'a str>,
    kind: Option<BlockedKind>,
    progress: Option<u8>,
}

impl<'a> SetProgramStatus<'a> {
    /// Creates a report for the root record with no optional metadata.
    pub const fn new(state: ProgramState) -> Self {
        Self {
            state,
            id: None,
            app: None,
            title: None,
            message: None,
            kind: None,
            progress: None,
        }
    }

    /// Addresses a child record. Ids have at most eight slash-separated segments, each 1–32
    /// ASCII letters, digits, `_`, `.`, `+`, or `-`, with at most 128 bytes in total.
    pub fn with_id(mut self, id: &'a str) -> Result<Self, ProgramStatusError> {
        if id.len() > 128 || id.split('/').count() > 8 || !id.split('/').all(valid_segment) {
            return Err(ProgramStatusError("id"));
        }
        self.id = Some(id);
        Ok(self)
    }

    /// Sets the machine-readable app name: 1–32 ASCII letters, digits, `_`, `.`, `+`, or `-`.
    pub fn with_app(mut self, app: &'a str) -> Result<Self, ProgramStatusError> {
        if !valid_segment(app) {
            return Err(ProgramStatusError("app"));
        }
        self.app = Some(app);
        Ok(self)
    }

    /// Sets a label of at most 192 UTF-8 bytes, without C0, DEL, or C1 control characters.
    pub fn with_title(mut self, title: &'a str) -> Result<Self, ProgramStatusError> {
        validate_text(title, 192, "title")?;
        self.title = Some(title);
        Ok(self)
    }

    /// Sets a message of at most 2048 UTF-8 bytes, without C0, DEL, or C1 control characters.
    pub fn with_message(mut self, message: &'a str) -> Result<Self, ProgramStatusError> {
        validate_text(message, 2048, "msg")?;
        self.message = Some(message);
        Ok(self)
    }

    /// Sets why the program is blocked. Returns an error for any other state.
    pub fn with_kind(mut self, kind: BlockedKind) -> Result<Self, ProgramStatusError> {
        if self.state != ProgramState::Blocked {
            return Err(ProgramStatusError("kind"));
        }
        self.kind = Some(kind);
        Ok(self)
    }

    /// Sets progress from 0 through 100. Only working and blocked reports support progress.
    pub const fn with_progress(mut self, progress: u8) -> Result<Self, ProgramStatusError> {
        if progress > 100 || !matches!(self.state, ProgramState::Working | ProgramState::Blocked) {
            return Err(ProgramStatusError("progress"));
        }
        self.progress = Some(progress);
        Ok(self)
    }
}

// Every field is bounded before construction, so even the largest encoded report is under
// the protocol's 4096-byte cap. Serialization cannot fail validation after output has started.
impl Command for SetProgramStatus<'_> {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(f, "\x1b]7501;state={}", self.state.as_str())?;
        if let Some(id) = self.id {
            write!(f, ":id={id}")?;
        }
        if let Some(app) = self.app {
            write!(f, ":app={app}")?;
        }
        if let Some(kind) = self.kind {
            write!(f, ":kind={}", kind.as_str())?;
        }
        if let Some(progress) = self.progress {
            write!(f, ":progress={progress}")?;
        }
        for (key, value) in [("title", self.title), ("msg", self.message)] {
            if let Some(value) = value {
                let mut encoded = String::new();
                BASE64_STANDARD.encode_string(value, &mut encoded);
                write!(f, ":{key}={encoded}")?;
            }
        }
        f.write_str("\x1b\\")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Program status is not supported by the Windows API.",
        ))
    }
}

impl_display!(for SetProgramStatus<'_>);

/// Asks which program-status reports the terminal supports.
///
/// ```no_run
/// use std::time::Duration;
///
/// use crossterm::{program_status::ProgramStatusSupport, query};
///
/// let support = query::ask(ProgramStatusSupport, Duration::from_secs(1))?;
/// println!("{}", support.is_some());
/// # std::io::Result::Ok(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramStatusSupport;

/// The reports that the terminal supports. Those that this version doesn't know are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupportedStatus {
    /// The states, without [`ProgramState::Clear`], which is always supported.
    pub states: Vec<ProgramState>,
    /// The reasons for [`ProgramState::Blocked`].
    pub kinds: Vec<BlockedKind>,
}

impl Query for ProgramStatusSupport {
    type Reply = SupportedStatus;

    fn request(&self) -> Vec<u8> {
        b"\x1b]7501;?\x1b\\".to_vec()
    }

    /// The reply is `ESC ] 7501 ; ? : states=a,b : kinds=c,d ST`. Both lists are optional.
    fn parse(&self, reply: &EscapeSequence) -> Option<SupportedStatus> {
        let fields = std::str::from_utf8(reply.payload()).ok()?;
        let mut fields = fields.strip_prefix("7501;")?.split(':');
        if reply.kind() != SequenceKind::Osc || fields.next() != Some("?") {
            return None;
        }

        let mut supported = SupportedStatus {
            states: STATES.to_vec(),
            kinds: KINDS.to_vec(),
        };
        for (key, values) in fields.filter_map(|field| field.split_once('=')) {
            let has = |name| values.split(',').any(|value| value == name);
            match key {
                "states" => supported.states.retain(|state| has(state.as_str())),
                "kinds" => supported.kinds.retain(|kind| has(kind.as_str())),
                _ => {}
            }
        }
        Some(supported)
    }
}

const STATES: [ProgramState; 5] = [
    ProgramState::Idle,
    ProgramState::Working,
    ProgramState::Done,
    ProgramState::Blocked,
    ProgramState::Error,
];

const KINDS: [BlockedKind; 3] = [
    BlockedKind::Permission,
    BlockedKind::Question,
    BlockedKind::Auth,
];

fn valid_segment(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

fn validate_text(value: &str, limit: usize, field: &'static str) -> Result<(), ProgramStatusError> {
    if value.len() > limit
        || value
            .chars()
            .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
    {
        return Err(ProgramStatusError(field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    // Serialize directly so these tests do not depend on Windows console ANSI support.
    fn encoded(command: &SetProgramStatus<'_>) -> String {
        let mut output = String::new();
        command.write_ansi(&mut output).unwrap();
        output
    }

    #[test]
    fn encodes_complete_report() {
        let status = SetProgramStatus::new(ProgramState::Blocked)
            .with_id("build/test")
            .unwrap()
            .with_app("cargo")
            .unwrap()
            .with_kind(BlockedKind::Question)
            .unwrap()
            .with_progress(37)
            .unwrap()
            .with_title("é")
            .unwrap()
            .with_message("Go?")
            .unwrap();
        assert_eq!(
            encoded(&status),
            "\x1b]7501;state=blocked:id=build/test:app=cargo:kind=question:progress=37:title=w6k=:msg=R28/\x1b\\"
        );
    }

    #[test]
    fn encodes_states_and_clear_targets() {
        for (state, name) in [
            (ProgramState::Idle, "idle"),
            (ProgramState::Working, "working"),
            (ProgramState::Done, "done"),
            (ProgramState::Blocked, "blocked"),
            (ProgramState::Error, "error"),
            (ProgramState::Clear, "clear"),
        ] {
            assert_eq!(
                encoded(&SetProgramStatus::new(state)),
                format!("\x1b]7501;state={name}\x1b\\")
            );
        }
        assert_eq!(
            encoded(
                &SetProgramStatus::new(ProgramState::Clear)
                    .with_id("build")
                    .unwrap()
            ),
            "\x1b]7501;state=clear:id=build\x1b\\"
        );
        for (kind, name) in [
            (BlockedKind::Permission, "permission"),
            (BlockedKind::Question, "question"),
            (BlockedKind::Auth, "auth"),
        ] {
            assert_eq!(
                encoded(
                    &SetProgramStatus::new(ProgramState::Blocked)
                        .with_kind(kind)
                        .unwrap()
                ),
                format!("\x1b]7501;state=blocked:kind={name}\x1b\\")
            );
        }
    }

    #[test]
    fn validates_identifiers() {
        let status = SetProgramStatus::new(ProgramState::Working);
        for id in [
            "",
            "/a",
            "a/",
            "a//b",
            "a:b",
            "a=b",
            "é",
            "a/b/c/d/e/f/g/h/i",
        ] {
            assert!(status.clone().with_id(id).is_err(), "{id}");
        }
        let segment = "x".repeat(32);
        assert!(status.clone().with_app(&segment).is_ok());
        assert!(status.clone().with_app(&"x".repeat(33)).is_err());
        assert!(status.clone().with_id(&"x".repeat(33)).is_err());
        assert!(status.clone().with_app("Aa0_.+-").is_ok());
        assert!(status.clone().with_id("Aa0_.+-/child").is_ok());
        for app in ["", "a/b", "a:b", "a=b", "a b", "é", "a\x1b\\"] {
            assert!(status.clone().with_app(app).is_err(), "{app:?}");
        }
        assert!(status.clone().with_id("a/b/c/d/e/f/g/h").is_ok());
        let id = format!("{segment}/{segment}/{segment}/{}", "x".repeat(29));
        assert_eq!(id.len(), 128);
        assert!(status.clone().with_id(&id).is_ok());
        assert!(status.with_id(&format!("{id}x")).is_err());
    }

    #[test]
    fn validates_text_bytes_and_controls() {
        let status = SetProgramStatus::new(ProgramState::Done);
        assert!(status.clone().with_title(&"é".repeat(96)).is_ok());
        assert!(status.clone().with_title(&"é".repeat(97)).is_err());
        assert!(status.clone().with_message(&"x".repeat(2048)).is_ok());
        assert!(status.clone().with_message(&"x".repeat(2049)).is_err());
        for code in (0..=31).chain(127..=159) {
            let text = char::from_u32(code).unwrap().to_string();
            assert!(status.clone().with_title(&text).is_err());
            assert!(status.clone().with_message(&text).is_err());
        }
        assert!(status.clone().with_message("a:;=雪").is_ok());
        assert_eq!(
            encoded(&status.with_message("").unwrap()),
            "\x1b]7501;state=done:msg=\x1b\\"
        );
    }

    #[test]
    fn validates_state_specific_fields() {
        for state in [ProgramState::Working, ProgramState::Blocked] {
            for progress in 0..=u8::MAX {
                assert_eq!(
                    SetProgramStatus::new(state).with_progress(progress).is_ok(),
                    progress <= 100
                );
            }
        }
        for state in [
            ProgramState::Idle,
            ProgramState::Done,
            ProgramState::Error,
            ProgramState::Clear,
        ] {
            assert!(SetProgramStatus::new(state).with_progress(50).is_err());
            assert!(
                SetProgramStatus::new(state)
                    .with_kind(BlockedKind::Auth)
                    .is_err()
            );
        }
        assert!(
            SetProgramStatus::new(ProgramState::Working)
                .with_kind(BlockedKind::Auth)
                .is_err()
        );
    }

    #[test]
    fn largest_report_fits_protocol_limits() {
        let id = format!("{0}/{0}/{0}/{1}", "x".repeat(32), "x".repeat(29));
        let app = "x".repeat(32);
        let title = "x".repeat(192);
        let msg = "x".repeat(2048);
        let report = SetProgramStatus::new(ProgramState::Blocked)
            .with_id(&id)
            .unwrap()
            .with_app(&app)
            .unwrap()
            .with_title(&title)
            .unwrap()
            .with_message(&msg)
            .unwrap()
            .with_kind(BlockedKind::Permission)
            .unwrap()
            .with_progress(100)
            .unwrap();
        assert!(encoded(&report).len() <= 4096);
    }

    #[cfg(windows)]
    #[test]
    fn winapi_is_explicitly_unsupported() {
        assert_eq!(
            SetProgramStatus::new(ProgramState::Working)
                .execute_winapi()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[rstest]
    #[case("?", &STATES, &KINDS)]
    #[case("?:states=done,later:kinds=auth:new=1", &[ProgramState::Done], &[BlockedKind::Auth])]
    #[case("?:states=", &[], &KINDS)]
    fn parses_support_reply(
        #[case] reply: &str,
        #[case] states: &[ProgramState],
        #[case] kinds: &[BlockedKind],
    ) {
        let expected = SupportedStatus {
            states: states.to_vec(),
            kinds: kinds.to_vec(),
        };
        assert_eq!(parse(&format!("\x1b]7501;{reply}\x1b\\")), Some(expected));
    }

    #[rstest]
    #[case("\x1b]7501;state=done\x07")]
    #[case("\x1b]7501;?x\x07")]
    #[case("\x1b]11;?\x07")]
    fn ignores_other_sequences(#[case] sequence: &str) {
        assert_eq!(parse(sequence), None);
    }

    fn parse(sequence: &str) -> Option<SupportedStatus> {
        let bytes = sequence.as_bytes().to_vec();
        ProgramStatusSupport.parse(&EscapeSequence::new(SequenceKind::Osc, bytes, false))
    }
}
