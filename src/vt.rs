//! Authority for terminal rendering, queries, and the filtered Viewer stream.
//!
//! Builds without `ghostty-vt` use the pure Rust backend. Enabling the feature
//! adds Ghostty and makes it the default. [`Vt::with_backend`] lets an embedding
//! host choose either enabled backend explicitly. The Ghostty Rust binding uses
//! the prebuilt XCFramework on Apple platforms and Zig 0.17 on Linux. The safe
//! native handles remain on dedicated worker threads.
//!
//! Backend selection is recorded in checkpoints. The framing, OSC policy and
//! Viewer-side query suppression apply regardless of which backend is selected.

mod backend;
mod framer;
mod render;

use serde::{Deserialize, Serialize};

use self::framer::Framer;
use self::render::Renderer;
use crate::PtySize;

const CHECKPOINT_VERSION: u8 = 3;
const CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;
const CHECKPOINT_ACTIONS: usize = 65_536;

pub use backend::{
    KeyAction, KeyCode, KeyEvent, KeyModifiers, MouseAction, MouseButton, MouseEvent,
    VtBackendError, VtBackendKind, VtInput, VtRenderDamage, VtRenderRow,
};
/// A terminal palette entry or its explicit RGB value.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

/// The visual cursor style requested by DECSCUSR.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CursorStyle {
    #[default]
    Default,
    BlinkBlock,
    SteadyBlock,
    BlinkUnderline,
    SteadyUnderline,
    BlinkVerticalBar,
    SteadyVerticalBar,
}

/// Which pointer events the application has requested.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseProtocolMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// Coordinate encoding for terminal mouse reports.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseProtocolEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayMetrics {
    pub cell_width_px: u16,
    pub cell_height_px: u16,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
}

impl Default for DisplayMetrics {
    fn default() -> Self {
        Self {
            cell_width_px: 8,
            cell_height_px: 16,
            foreground: [229; 3],
            background: [0; 3],
            cursor: [229; 3],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    Working,
    Blocked,
    Idle,
    Done,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProgramStatus {
    pub state: ProgramState,
    pub message: String,
}

/// Display text supplied by a process over OSC 9 or OSC 777.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TermNotification {
    pub title: Option<String>,
    pub body: String,
}

/// The state reported by an OSC 9;4 progress frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Clear,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

/// A process-reported progress update.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProgressUpdate {
    pub state: ProgressState,
    /// Percentage in 0..=100 when the frame supplies a value.
    pub progress: Option<u8>,
}

/// A boundary reported by OSC 133 in the order it arrived on the PTY.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellBoundary {
    PromptStart,
    CommandStart,
    CommandExecuted,
    CommandFinished { exit_code: Option<i32> },
}

/// Program-provided display text. Only the embedding host can authorize a resume.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UntrustedResumeHint {
    pub command_line: String,
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TermMeta {
    pub status: Option<ProgramStatus>,
    pub resume_hint: Option<UntrustedResumeHint>,
    pub cwd_hint: Option<String>,
    pub title: Option<String>,
    /// The latest progress report, cleared by OSC 9;4;0.
    pub progress: Option<ProgressUpdate>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TermEvent {
    StatusChanged(Option<ProgramStatus>),
    ResumeHintChanged(UntrustedResumeHint),
    CwdChanged(String),
    TitleChanged(String),
    Notification(TermNotification),
    Progress(ProgressUpdate),
    ShellBoundary(ShellBoundary),
    /// Structured extension OSC frame (e.g. OSC 99, 633, 3008, 7501 KV, 7577 signed, 7900, 7901).
    /// Stripped from the Viewer byte stream and surfaced only on the host event channel.
    Osc { code: u16, payload: Vec<u8> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    AltScreen,
    ReplayGap,
    ScreenGap,
    Busy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
    pub raw_offset: u64,
    pub visible_text: String,
    pub history_tail: Option<String>,
    pub incomplete_reason: Option<IncompleteReason>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScrollbackLine {
    pub line: u64,
    pub text: String,
    pub ansi: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScrollbackPage {
    /// The selected lines in screen order, oldest first.
    pub lines: Vec<ScrollbackLine>,
    pub next_before: Option<u64>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenCell {
    pub text: String,
    pub wide: bool,
    pub wide_continuation: bool,
    pub foreground: Color,
    pub background: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenCursor {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
    pub style: CursorStyle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputModes {
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: MouseProtocolMode,
    pub mouse_encoding: MouseProtocolEncoding,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VtSnapshot {
    pub size: PtySize,
    pub stream_offset: u64,
    pub alt_screen: bool,
    /// Visible cells in row-major order, including empty and wide-continuation cells.
    pub cells: Vec<ScreenCell>,
    /// One soft-wrap flag for each visible row.
    pub wrapped_rows: Vec<bool>,
    pub cursor: ScreenCursor,
    pub input_modes: InputModes,
    pub display_metrics: DisplayMetrics,
    /// Safe ANSI visual redraw for a Viewer. Recovery uses [`VtCheckpoint`].
    pub ansi: Vec<u8>,
}

/// Owned rows changed since the previous render update. Full snapshots are independent.
/// The cursor and input modes are included even if no cells changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VtRenderUpdate {
    pub size: PtySize,
    pub stream_offset: u64,
    pub alt_screen: bool,
    pub damage: VtRenderDamage,
    pub rows: Vec<VtRenderRow>,
    pub cursor: ScreenCursor,
    pub input_modes: InputModes,
    pub display_metrics: DisplayMetrics,
}

#[derive(Default)]
pub struct VtUpdate {
    /// Offset at the start of `filtered` in the Viewer stream.
    pub stream_offset: u64,
    pub filtered: Vec<u8>,
    pub responses: Vec<Vec<u8>>,
    pub events: Vec<TermEvent>,
}

/// An opaque, bounded replay tape for reconstructing the exact engine, including
/// an unfinished escape sequence or UTF-8 scalar. The host stores this alongside
/// the matching holder generation and terminal identity in protected storage.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VtCheckpoint {
    version: u8,
    backend: VtBackendKind,
    initial_size: PtySize,
    tape: Vec<u8>,
    actions: Vec<CheckpointAction>,
    history_start: u64,
}

impl VtCheckpoint {
    pub fn backend(&self) -> VtBackendKind {
        self.backend
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CheckpointAction {
    offset: usize,
    action: Action,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Action {
    Resize(PtySize),
    SetDisplayMetrics(DisplayMetrics),
    ClearStatus,
}

#[derive(Debug, thiserror::Error)]
pub enum VtRestoreError {
    #[error("unsupported VT checkpoint version {0}")]
    Version(u8),
    #[error("VT checkpoint exceeded its replay budget")]
    Limit,
    #[error("invalid VT checkpoint size or action offset")]
    Invalid,
    #[error(transparent)]
    Backend(#[from] VtBackendError),
}

pub struct Vt {
    kind: VtBackendKind,
    framer: Framer,
    renderer: Renderer,
    raw_offset: u64,
    checkpoint: Option<VtCheckpoint>,
    gap: Option<IncompleteReason>,
}

impl Vt {
    /// Starts an authority at raw offset zero with a validated terminal size.
    ///
    /// # Panics
    /// Panics if `size` is invalid or the default backend fails to initialize.
    /// Use [`Vt::try_new`] to handle these errors explicitly.
    pub fn new(size: PtySize) -> Self {
        Self::try_new(size).expect("initialize default terminal backend")
    }

    pub fn try_new(size: PtySize) -> Result<Self, VtBackendError> {
        Self::with_backend(size, VtBackendKind::default())
    }

    pub fn with_backend(size: PtySize, backend: VtBackendKind) -> Result<Self, VtBackendError> {
        if !size.is_valid() {
            return Err(VtBackendError::InvalidSize);
        }
        Ok(Self {
            kind: backend,
            framer: Framer::default(),
            renderer: Renderer::new(size, backend)?,
            raw_offset: 0,
            checkpoint: Some(VtCheckpoint {
                version: CHECKPOINT_VERSION,
                backend,
                initial_size: size,
                tape: Vec::new(),
                actions: Vec::new(),
                history_start: 0,
            }),
            gap: None,
        })
    }

    pub fn backend(&self) -> VtBackendKind {
        self.kind
    }

    pub fn encode_input(&mut self, input: &[VtInput]) -> Result<Vec<u8>, VtBackendError> {
        self.renderer.encode_input(input)
    }

    /// Reconstructs a checkpoint without re-emitting any historical terminal reply.
    pub fn restore(checkpoint: VtCheckpoint) -> Result<Self, VtRestoreError> {
        if checkpoint.version != CHECKPOINT_VERSION {
            return Err(VtRestoreError::Version(checkpoint.version));
        }
        if checkpoint.tape.len() > CHECKPOINT_BYTES || checkpoint.actions.len() > CHECKPOINT_ACTIONS
        {
            return Err(VtRestoreError::Limit);
        }
        if !checkpoint.initial_size.is_valid() {
            return Err(VtRestoreError::Invalid);
        }
        let mut vt = Self::with_backend(checkpoint.initial_size, checkpoint.backend)?;
        vt.checkpoint = None;
        let mut start = 0;
        for event in &checkpoint.actions {
            let input = checkpoint
                .tape
                .get(start..event.offset)
                .ok_or(VtRestoreError::Invalid)?;
            vt.advance(input, false, None, None);
            match event.action {
                Action::Resize(size) if size.is_valid() => vt.renderer.resize(size),
                Action::Resize(_) => return Err(VtRestoreError::Invalid),
                Action::SetDisplayMetrics(metrics) => vt.renderer.set_metrics(metrics),
                Action::ClearStatus => {
                    vt.clear_status();
                }
            }
            start = event.offset;
        }
        vt.advance(&checkpoint.tape[start..], false, None, None);
        if !vt.is_continuous() {
            return Err(VtRestoreError::Invalid);
        }
        vt.renderer
            .restore_history_start(checkpoint.history_start)?;
        vt.checkpoint = Some(checkpoint);
        Ok(vt)
    }

    /// Returns a complete recovery tape when continuous history fits the replay budget.
    pub fn checkpoint(&self) -> Option<VtCheckpoint> {
        if !self.is_continuous() {
            return None;
        }
        let mut checkpoint = self.checkpoint.clone()?;
        checkpoint.history_start = self.renderer.history_start().ok()?;
        Some(checkpoint)
    }

    pub fn raw_offset(&self) -> u64 {
        self.raw_offset
    }

    pub fn stream_offset(&self) -> u64 {
        self.renderer.stream_offset()
    }

    pub fn size(&self) -> PtySize {
        self.renderer.size()
    }

    pub fn is_continuous(&self) -> bool {
        self.gap.is_none() && !self.renderer.failed()
    }

    pub fn at_ground(&self) -> bool {
        self.is_continuous() && self.framer.at_ground() && self.renderer.can_snapshot()
    }

    /// Updates the PTY geometry used by the authority and its query replies.
    ///
    /// # Panics
    /// Panics when `size` is outside the supported range.
    pub fn resize(&mut self, size: PtySize) {
        assert!(size.is_valid(), "invalid VT size");
        if size != self.size() {
            self.record(Action::Resize(size));
            self.renderer.resize(size);
        }
    }

    pub fn set_display_metrics(&mut self, metrics: DisplayMetrics) {
        self.record(Action::SetDisplayMetrics(metrics));
        self.renderer.set_metrics(metrics);
    }

    pub fn meta(&self) -> &TermMeta {
        self.renderer.meta()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.is_continuous() && self.renderer.bracketed_paste()
    }

    /// Records the host-observed return of the foreground job to its root shell.
    pub fn clear_status(&mut self) -> Option<TermEvent> {
        let event = self.renderer.clear_status()?;
        self.record(Action::ClearStatus);
        Some(event)
    }

    /// Advances the raw cursor after missing holder output. The last known
    /// screen is retained for an explicitly incomplete read.
    pub fn skip_to(&mut self, raw_offset: u64) {
        self.raw_offset = self.raw_offset.max(raw_offset);
        self.mark_gap(IncompleteReason::ReplayGap);
    }

    pub fn mark_gap(&mut self, reason: IncompleteReason) {
        self.checkpoint = None;
        self.gap = Some(match reason {
            IncompleteReason::ReplayGap => IncompleteReason::ReplayGap,
            _ => IncompleteReason::ScreenGap,
        });
    }

    pub fn feed(&mut self, bytes: &[u8]) -> VtUpdate {
        self.feed_observing(bytes, None)
    }

    pub(crate) fn feed_observing(
        &mut self,
        bytes: &[u8],
        observe: Option<&mut dyn FnMut(ProgramState, String) -> bool>,
    ) -> VtUpdate {
        self.feed_with_checkpoint(bytes, observe, None)
    }

    pub(crate) fn feed_with_checkpoint(
        &mut self,
        bytes: &[u8],
        observe: Option<&mut dyn FnMut(ProgramState, String) -> bool>,
        ground: Option<&mut Option<VtSnapshot>>,
    ) -> VtUpdate {
        if let Some(checkpoint) = self.checkpoint.as_mut() {
            if bytes.len() > CHECKPOINT_BYTES - checkpoint.tape.len() {
                self.checkpoint = None;
            } else {
                checkpoint.tape.extend_from_slice(bytes);
            }
        }
        self.advance(bytes, true, observe, ground)
    }

    pub(crate) fn settled_text(&self) -> Option<String> {
        self.at_ground()
            .then(|| self.renderer.settled_text())
            .flatten()
    }

    pub fn snapshot(&self) -> Option<VtSnapshot> {
        self.try_snapshot().ok().flatten()
    }

    pub fn try_snapshot(&self) -> Result<Option<VtSnapshot>, VtBackendError> {
        self.at_ground()
            .then(|| self.renderer.snapshot())
            .transpose()
    }

    pub fn render_update(&mut self) -> Result<Option<VtRenderUpdate>, VtBackendError> {
        if !self.at_ground() {
            return Ok(None);
        }
        self.renderer.render_update()
    }

    pub fn read_screen(&self, history_lines: usize) -> ScreenSnapshot {
        self.renderer.read_screen(
            self.raw_offset,
            self.gap.or(self
                .renderer
                .failed()
                .then_some(IncompleteReason::ScreenGap)),
            history_lines,
        )
    }

    pub fn fetch_scrollback(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        self.renderer.fetch_scrollback(before_line, limit)
    }

    fn advance(
        &mut self,
        bytes: &[u8],
        publish: bool,
        observe: Option<&mut dyn FnMut(ProgramState, String) -> bool>,
        ground: Option<&mut Option<VtSnapshot>>,
    ) -> VtUpdate {
        let mut update = VtUpdate {
            stream_offset: self.stream_offset(),
            ..VtUpdate::default()
        };
        self.raw_offset = self
            .raw_offset
            .checked_add(bytes.len() as u64)
            .expect("terminal raw offset exhausted");
        if self.is_continuous() {
            self.renderer.advance(
                &mut self.framer,
                bytes,
                publish.then_some(&mut update),
                observe,
                ground,
            );
            if self.renderer.failed() {
                self.mark_gap(IncompleteReason::ScreenGap);
                update.filtered.clear();
                update.responses.clear();
            }
        }
        update
    }

    fn record(&mut self, action: Action) {
        if let Some(checkpoint) = self.checkpoint.as_mut() {
            if checkpoint.actions.len() == CHECKPOINT_ACTIONS {
                self.checkpoint = None;
            } else {
                checkpoint.actions.push(CheckpointAction {
                    offset: checkpoint.tape.len(),
                    action,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_observer_uses_each_original_osc_boundary() {
        let mut vt = Vt::new(PtySize::default());
        let mut captures = Vec::new();
        let mut observe = |state, text| {
            captures.push((state, text));
            true
        };
        vt.feed_observing(b"one\x1b]7501;bloc", Some(&mut observe));
        vt.feed_observing(
            b"ked\x07two\x1b]7501;blocked\x07three\x1b]7501;working\x07",
            Some(&mut observe),
        );
        assert_eq!(
            captures,
            [
                (ProgramState::Blocked, "one".into()),
                (ProgramState::Blocked, "onetwo".into()),
            ],
        );
        assert_eq!(vt.settled_text().as_deref(), Some("onetwothree"));
        vt.feed(b"\x1b[8mconcealed\x1b[0m");
        assert!(vt.settled_text().is_none());
    }

    #[test]
    fn a_waiting_viewer_can_resume_between_synchronized_frames_in_one_read() {
        let backends = [
            VtBackendKind::Rust,
            #[cfg(feature = "ghostty-vt")]
            VtBackendKind::Ghostty,
        ];
        for backend in backends {
            let mut vt = Vt::with_backend(PtySize::default(), backend).unwrap();
            let mut checkpoint = None;
            let update = vt.feed_with_checkpoint(
                b"\x1b[?2026hfirst\x1b[?2026l\x1b[?2026hsecond",
                None,
                Some(&mut checkpoint),
            );
            assert!(vt.try_snapshot().unwrap().is_none());
            let checkpoint = checkpoint.unwrap();
            let offset = usize::try_from(checkpoint.stream_offset - update.stream_offset).unwrap();
            assert_eq!(&update.filtered[offset..], b"\x1b[?2026hsecond");
            let mut viewer = Vt::new(checkpoint.size);
            viewer.feed(&checkpoint.ansi);
            assert_eq!(viewer.read_screen(0).visible_text.trim(), "first");
        }
    }

    #[test]
    fn snapshot_waits_for_utf8_and_control_sequences() {
        let mut vt = Vt::new(PtySize::default());
        let first = vt.feed(b"x\xe7\x95");
        assert_eq!(first.filtered, b"x");
        assert!(vt.snapshot().is_none());
        let second = vt.feed(b"\x8c\x1b[3");
        assert_eq!(second.stream_offset, 1);
        assert_eq!(second.filtered, "界".as_bytes());
        assert!(vt.snapshot().is_none());
        let third = vt.feed(b"1my\x1b]5");
        assert_eq!(third.stream_offset, 4);
        assert_eq!(third.filtered, b"\x1b[31my");
        assert!(vt.snapshot().is_none());
        assert!(vt.feed(b"2;c;VT-TEST\x1b").filtered.is_empty());
        assert!(vt.snapshot().is_none());
        assert!(vt.feed(b"\\").filtered.is_empty());
        let snapshot = vt.snapshot().unwrap();
        assert_eq!(snapshot.stream_offset, 10);
        assert_eq!(snapshot.cells[1].text, "界");
        assert!(snapshot.cells[1].wide);
        assert!(snapshot.cells[2].wide_continuation);
        assert_eq!(snapshot.cells[3].foreground, Color::Idx(1));
        assert!(!snapshot.ansi.windows(6).any(|part| part == b"VT-TES"));
    }

    #[test]
    fn filters_clipboard_and_answers_each_query_once_for_every_chunk_boundary() {
        let prefix = b"\x1b[4;8H";
        let queries = b"\x1b[c\x1b[>0c\x1b[5n\x1b[6n\x1b[?6n\x1b]10;?;?;?\x07\x1b[16t";
        let hidden = b"\x1b]52;c;CLIP\x07\x9d52;p;?\x9c\xc2\x9d52;;IGNORED\xc2\x9c\x1bPtmux;\x1b\x1b]52;c;NESTED\x1b\\";
        let input = [
            prefix,
            queries.as_slice(),
            hidden.as_slice(),
            "界!".as_bytes(),
        ]
        .concat();
        let expected_stream = [prefix, "界!".as_bytes()].concat();
        let expected_responses = [
            b"\x1b[?1;2c".as_slice(),
            b"\x1b[>0;1;0c",
            b"\x1b[0n",
            b"\x1b[4;8R",
            b"\x1b[?4;8R",
            b"\x1b]10;rgb:e5e5/e5e5/e5e5\x1b\\",
            b"\x1b]11;rgb:0000/0000/0000\x1b\\",
            b"\x1b]12;rgb:e5e5/e5e5/e5e5\x1b\\",
            b"\x1b[6;16;8t",
        ];
        for split in 0..=input.len() {
            let mut vt = Vt::new(PtySize::default());
            let first = vt.feed(&input[..split]);
            let second = vt.feed(&input[split..]);
            assert_eq!(first.stream_offset, 0, "at raw split {split}");
            assert_eq!(second.stream_offset, first.filtered.len() as u64);
            assert_eq!([first.filtered, second.filtered].concat(), expected_stream);
            assert_eq!(
                [first.responses, second.responses].concat(),
                expected_responses
            );
            assert!(vt.at_ground());
            assert_eq!(vt.raw_offset(), input.len() as u64);
            assert_eq!(vt.stream_offset(), expected_stream.len() as u64);
        }
    }

    #[test]
    fn oversize_control_string_remains_filtered_through_its_terminator() {
        let mut vt = Vt::new(PtySize::default());
        assert!(vt.feed(b"\x1b]52;c;").filtered.is_empty());
        for _ in 0..100 {
            assert!(vt.feed(&[b'X'; 4096]).filtered.is_empty());
        }
        assert!(vt.snapshot().is_none());
        assert_eq!(vt.feed(b"\x07visible").filtered, b"visible");
        assert_eq!(vt.read_screen(0).visible_text, "visible");
    }

    #[test]
    fn checkpoint_recovers_partial_osc_and_utf8_with_explicit_gaps() {
        let mut live = Vt::new(PtySize::default());
        live.feed(b"\x1b[5n\x1b]7501;working;busy\x07\x1b]2;ti");
        live.resize(PtySize { rows: 6, cols: 12 });
        assert_eq!(live.clear_status(), Some(TermEvent::StatusChanged(None)));
        let data = postcard::to_stdvec(&live.checkpoint().unwrap()).unwrap();
        let mut restored = Vt::restore(postcard::from_bytes(&data).unwrap()).unwrap();
        assert!(restored.snapshot().is_none());
        assert_eq!(restored.raw_offset(), live.raw_offset());
        assert_eq!(
            restored.feed(b"tle\x07\xe7\x95").events,
            [TermEvent::TitleChanged("title".into())]
        );
        live.feed(b"tle\x07\xe7\x95");
        let mut restored = Vt::restore(restored.checkpoint().unwrap()).unwrap();
        assert!(restored.snapshot().is_none());
        let delta = restored.feed(b"\x8c");
        assert_eq!(delta.filtered, live.feed(b"\x8c").filtered);
        assert!(delta.responses.is_empty());
        assert_eq!(restored.snapshot(), live.snapshot());
        assert_eq!(restored.meta(), live.meta());

        restored.skip_to(restored.raw_offset() + 100);
        assert!(restored.checkpoint().is_none());
        assert!(restored.snapshot().is_none());
        assert!(restored.feed(b"\x1b[5n").responses.is_empty());
        let last = restored.read_screen(10);
        assert_eq!(last.incomplete_reason, Some(IncompleteReason::ReplayGap));
        assert_eq!(last.visible_text, "界");
        assert!(last.history_tail.is_none());
    }

    #[test]
    fn checkpoints_stop_at_the_budget_without_invalidating_a_live_screen() {
        let mut vt = Vt::new(PtySize::default());
        // One oversized, still-open string exercises the storage limit without
        // causing a corresponding unbounded string or Viewer stream.
        let bytes = vec![b'0'; CHECKPOINT_BYTES];
        vt.feed(b"\x1b]0;");
        assert!(vt.feed(&bytes).filtered.is_empty());
        assert!(vt.checkpoint().is_none());
        assert!(vt.is_continuous());
        assert!(vt.snapshot().is_none());
        assert_eq!(vt.feed(b"\x07ok").filtered, b"ok");
        assert!(vt.snapshot().is_some());
    }

    #[test]
    fn status_and_hints_do_not_enable_input_or_history_capture() {
        let mut vt = Vt::new(PtySize { rows: 2, cols: 20 });
        vt.feed(b"first\r\nsecond\r\nvisible");
        assert_eq!(vt.read_screen(10).history_tail.as_deref(), Some("first"));
        let update = vt.feed(b"\x1b]7501;blocked;Needs approval\x07\x1b]7577;echo unsafe;file:///tmp\x1b\\\x1b]7;file:///tmp\x07");
        assert!(update.filtered.is_empty());
        assert!(update.responses.is_empty());
        assert_eq!(
            vt.meta().status.as_ref().unwrap().state,
            ProgramState::Blocked
        );
        assert_eq!(
            vt.meta().resume_hint.as_ref().unwrap().command_line,
            "echo unsafe"
        );
        assert_eq!(vt.meta().cwd_hint.as_deref(), Some("file:///tmp"));
        assert_eq!(
            vt.read_screen(10).incomplete_reason,
            Some(IncompleteReason::Busy)
        );
        assert!(vt.read_screen(10).history_tail.is_none());
        assert_eq!(vt.clear_status(), Some(TermEvent::StatusChanged(None)));
        vt.feed(b"\x1b[?1049hhidden");
        assert_eq!(
            vt.read_screen(10).incomplete_reason,
            Some(IncompleteReason::AltScreen)
        );
        assert!(vt.read_screen(10).history_tail.is_none());
        vt.feed(b"\x1b[?1049l");
        assert_eq!(vt.read_screen(10).history_tail.as_deref(), Some("first"));
    }

    #[test]
    fn history_pages_use_exclusive_line_ids_and_respect_erase() {
        let mut vt = Vt::new(PtySize { rows: 2, cols: 10 });
        vt.feed(b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        let newest = vt.fetch_scrollback(u64::MAX, 2);
        assert_eq!(
            newest
                .lines
                .iter()
                .map(|line| line.line)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(newest.next_before, Some(1));
        let older = vt.fetch_scrollback(newest.next_before.unwrap(), 2);
        assert_eq!(older.lines[0].text, "zero");
        assert!(older.next_before.is_none());
        assert!(vt.fetch_scrollback(u64::MAX, 0).lines.is_empty());
        vt.feed(b"\x1b[3Jfive\r\nsix");
        let newest = vt.fetch_scrollback(u64::MAX, 2);
        assert_eq!(newest.lines[0].line, 3);
        assert!(newest.truncated);
    }
}
