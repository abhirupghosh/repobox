//! Docker Compose detection and execution.

mod detect;
mod driver;
mod generate;
mod model;

pub use detect::{detect_compose_files, detect_configuration, detect_repository};
pub use driver::ComposeRuntime;
pub use generate::{GeneratedBuild, GeneratedComposeSpec, GeneratedService, generate_project};
