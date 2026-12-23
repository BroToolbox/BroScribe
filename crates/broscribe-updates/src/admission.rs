//! Install admission: the recording agent's fenced promise that nothing
//! records while an installation is replaced.
//!
//! Producer contract (the agent, over IPC; not a local flag or snapshot):
//! - `acquire` is decided under the agent's session mutex. It refuses with
//!   [`codes::RECORDING_ACTIVE`] while any recording is capturing, paused,
//!   in its stop grace or stopped but not saved yet, and with
//!   [`codes::BUSY`] while another admission is held. A grant records a
//!   fence token strictly greater than every token the agent granted
//!   before (persisted across agent restarts) and its holder connection.
//! - While an admission is held, every way to start capture (record.start,
//!   automatic detection, sample and audio-check capture) is refused under
//!   the same mutex, so no capture can begin between `confirm` and a rename.
//! - `confirm` is a round trip naming the token; it fails unless that token
//!   is still the held admission and nothing records.
//! - The admission ends when the lease is dropped (explicit release), when
//!   the holder's connection closes (holder died) or when the agent exits; a
//!   later `confirm` with the old token then fails.
//!
//! The updater confirms immediately before every irreversible step and
//! aborts on any error.

use broscribe_core::Result;

#[cfg(any(test, feature = "test-support"))]
mod fake;
#[cfg(any(test, feature = "test-support"))]
pub use fake::FakeInstallAdmission;

/// One held admission. Dropping it releases the admission.
pub trait InstallLease: Send {
    /// The agent's fence token for this admission.
    fn fence(&self) -> u64;
    /// Re-validates with the agent that this admission is still held and
    /// nothing records.
    fn confirm(&self) -> Result<()>;
}
