//! Hosted Daytona runtime: one long-lived sandbox per worktree.
//!
//! The shape differs from Modal's in one decision that colours everything
//! else. Modal bakes a checkout into an image and allocates a tunnel per
//! launch, so a launch *is* a sandbox and tearing one down deletes it. Daytona
//! creates a sandbox once per worktree, gives it a hostname that is stable
//! across stop/start because the sandbox id is invariant, and lets it be
//! stopped and resumed with its filesystem intact. So:
//!
//! - `stack up` **creates or resumes**; it does not create a second sandbox
//!   for a worktree that already has one, because that is the billing failure
//!   this whole design exists to avoid.
//! - `stack down` **stops** and leaves the record. Only `stack down --delete`
//!   deletes. This is the inversion of Modal's record handling.
//!
//! This commit carries the vocabulary that decision needs and the sidecar
//! that speaks to the control plane, but nothing that drives them: the
//! runtime arrives next, so every verb's JSON and every measured SDK
//! behaviour is reviewable — and executed by CI against a fake SDK — before a
//! launch path exists to call it.

pub mod lifecycle;
pub mod sidecar;
pub mod snapshot;

pub use lifecycle::{SandboxPhase, SupervisorStatus, looks_absent};
pub use sidecar::API_KEY_ENV;
pub use snapshot::{DEFAULT_SNAPSHOT, SNAPSHOT_ENV};

/// The provider name every record, lock and bundle this crate writes carries.
///
/// The `hosted/<provider>/` record directory is keyed on it, so it is also the
/// token `stack status` and `stack down` dispatch on — never argv.
pub const PROVIDER: &str = "daytona";
