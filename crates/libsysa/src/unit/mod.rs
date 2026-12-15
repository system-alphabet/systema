//! Typed unit model shared by System A and the unit finders.
//!
//! [`types`] mirrors the unit-file sections a finder parses, [`template`]
//! materializes concrete instances of IR template definitions, and
//! [`config_map`] converts between the typed model and the flattened directive
//! map carried by [`UnitIR::config`](crate::ir::UnitIR::config) and
//! `UnitConfig::config_json`.
//!
//! The model lives in the common library rather than in a finder crate:
//! System A maintains the merged, defaulted definition after ingestion, so it
//! owns the typed view even though parsing unit files remains exclusively the
//! Finder's job.

pub mod config_map;
pub mod projection;
pub mod template;
pub mod types;
