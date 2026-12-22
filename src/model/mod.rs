//! Data model for mc-manager.
//!
//! - [`installation`]: the on-disk installation layout, the `mc-manager.json`
//!   manifest types ([`Installation`], [`ModEntry`], [`PackEntry`],
//!   [`ModSource`], [`ServerConfig`]) and the CRUD registry. The directory
//!   scan of `data/installations/` *is* the registry — there is no central
//!   index file.
//! - [`settings`]: application settings (`data/settings.json`) with
//!   default-merging load, atomic save and legacy-key migration.

pub mod installation;
pub mod settings;

pub use installation::{
    Installation, InstallationError, ModEntry, ModLoader, ModSource, PackEntry, ServerConfig,
};
pub use settings::{BackupSettings, LlmProvider, LlmSettings, Settings};
