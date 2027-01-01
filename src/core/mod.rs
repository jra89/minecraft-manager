//! Core functionality: clients for external services and local runtimes.
//!
//! - [`app_update`]: updates MC Manager itself from its GitHub releases.
//! - [`archive`]: unpacks downloaded zip and tar.gz archives safely.
//! - [`backup`]: installation configuration backups (manifest + config
//!   files, never the re-downloadable jars) — manual and throttled
//!   automatic backups, `backup.json` manifests, retention and listing.
//! - [`client_install`]: idempotent client file installer (jar, libraries,
//!   natives, assets).
//! - [`disk_space`]: refuses writes that would fill the disk.
//! - [`download`]: large, resumable downloads verified by SHA-256.
//! - [`file_manager`]: show a folder in Explorer / Finder / xdg-open.
//! - [`import`]: scan an existing Minecraft folder (launcher instance,
//!   `.minecraft` or server) and import it as a new installation.
//! - [`java`]: Java runtime detection and Temurin (Adoptium) auto-download.
//! - [`launcher`]: builds the client `java` command line and runs the game
//!   as a supervised process (the Play button).
//! - [`loader`]: installs mod loaders (NeoForge, Forge, Fabric) for the
//!   client and the dedicated server.
//! - [`mojang`]: Mojang's public Minecraft APIs (versions, assets, libraries).
//! - [`mod_install`]: add/remove service for an installation's mods.
//! - [`mod_update`]: updates mods together with the mods they need.
//! - [`maven`]: readers for Maven version lists and poms.
//! - [`players`]: finds who played an installation's worlds before.
//! - [`repair`]: finds and repairs duplicate, damaged and unlisted mod files.
//! - [`restore_point`]: copies of an installation's mods, settings and worlds
//!   to go back to when a change breaks it.
//! - [`short_lived`]: whole-installation copies saved before the chat
//!   assistant changes something, deleted after a week.
//! - [`server_files`]: dedicated server jar download + provisioning.
//! - [`server_process`]: dedicated server process manager (start, console,
//!   stop).

pub mod app_update;
pub mod archive;
pub mod backup;
pub mod client_install;
pub mod disk_space;
pub mod download;
pub mod file_manager;
pub mod import;
pub mod java;
pub mod launcher;
pub mod loader;
pub mod maven;
pub mod mod_install;
pub mod mod_update;
pub mod mojang;
pub mod players;
pub mod repair;
pub mod restore_point;
pub mod server_files;
pub mod server_process;
pub mod short_lived;
