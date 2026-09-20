//! The provider-neutral half of Repobox's hosted sandbox runtimes.
//!
//! `repobox-runtime-modal` was already mostly provider-neutral: the checkout
//! lock, the 0600 record, the TTL reap's `proves_absence` policy, the
//! 000/502/200 readiness class, the secret allowlist and the two-layer
//! redactor each encode a rule about *hosted sandboxes in general* rather than
//! about Modal. This crate holds them once so the next correction lands on one
//! copy, and each provider crate keeps only what its control plane makes
//! different.
//!
//! What stays with a provider: its runtime type, its sidecar script and verb
//! semantics, its image or snapshot build, and the wording of its own refusals.

pub mod bundle;
pub mod ignore;
pub mod lock;
pub mod logs;
pub mod python;
pub mod ready;
pub mod reap;
pub mod record;
pub mod redact;
pub mod roots;
pub mod runtime;
pub mod secrets;
pub mod selection;
pub mod sidecar;
pub mod supervisor;
