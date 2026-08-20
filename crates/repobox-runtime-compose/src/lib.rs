//! Docker Compose detection and execution.

mod detect;
mod driver;
mod generate;
mod model;

pub use detect::{detect_compose_files, detect_configuration, detect_repository};
pub use driver::{ComposeRuntime, ImageBindingService};
pub use generate::{
    GeneratedBuild, GeneratedComposeSpec, GeneratedHealthcheck, GeneratedService, generate_project,
};
