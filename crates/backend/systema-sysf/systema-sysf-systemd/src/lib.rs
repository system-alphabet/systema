//! Systemd unit discovery and parsing for System F.
//!
//! The `systema-sysf.systemd` finder executable: discovers and parses systemd
//! unit files and converts them into the unified
//! [`UnitIR`](systema_sysf::ir::UnitIR) representation.  The typed unit model
//! it builds lives in the shared library (`sysa::unit::types`); parsing itself
//! stays here — System A never reads unit files.

// The typed unit model and its IR directive-map conversion live in the shared
// library so System A can hold them without depending on a finder crate.
pub use sysa::unit::{config_map, types};

pub mod finder;
pub mod loader;
pub mod parser;
