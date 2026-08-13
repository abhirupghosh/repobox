//! Xata control-plane provider for preprod and sandbox database branches.
//!
//! This adapter must never be selected for production. Neura production data
//! remains on `PlanetScale`; Xata is used only for preprod and ephemeral sandboxes.

mod client;
mod models;

pub use client::{XataClient, XataCredentials, XataDefaults};
