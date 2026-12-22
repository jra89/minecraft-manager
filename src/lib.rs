//! mc-manager library target.
//!
//! Core functionality (external API clients), the data model and the mod
//! database clients live here so they can be reused by the binary, examples
//! and integration tests.

pub mod core;
pub mod errors;
pub mod llm;
pub mod model;
pub mod mods;
