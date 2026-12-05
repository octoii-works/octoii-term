//! A persistent PTY holder and authoritative terminal engine.

mod client;
mod holder;
mod holder_main;
mod launcher;
mod manager;
pub mod process;
pub mod protocol;
pub mod vt;
#[cfg(windows)]
mod windows;

pub use protocol::{
    CancelReason, DescendantStatus, HolderAuthToken, HolderStats, HolderTermStats, ProcessExit,
    ProcessIdentity, ProcessSignal, PtySize, ReplayGap, SendOutcome, TermId, TermInfo,
    TermSpawnSpec, TermState, TerminationReceipt,
};

pub use launcher::{BOOTSTRAP_ACK, HolderCredentialStore, HolderLauncher, LaunchError};
pub use manager::{
    AttachFrame, ControlPrincipal, DeliveryMode, EngineEvent, InjectorPrincipal, KeyInput,
    ScreenBoundary, ScreenObservation, TermCheckpoint, TermError, TermHandle, TermManager,
    TermOptions, TerminalAttachment, ViewerId, ViewerRole,
};

pub use holder_main::{HolderLaunchConfig, run_holder_main};
