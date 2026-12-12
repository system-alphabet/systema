//! Unit definitions and transformations consumed by System A.
//!
//! The typed unit model is shared from `sysa::unit::types`, while unit-file
//! discovery and parsing remain exclusively in System F: the loader submodule
//! only injects default dependencies into definitions already held in memory,
//! and enablement (`UnitFile::enabled`) arrives already decided by the
//! Finder's scan of the unit search paths.

pub use sysa::unit::types;
pub mod loader;
pub mod template;
