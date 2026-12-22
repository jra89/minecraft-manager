//! Mod databases: clients for the registries the app searches for mods and
//! resource packs.
//!
//! - [`modrinth`]: Modrinth's public API (<https://api.modrinth.com/v2>) —
//!   the app's primary mod database. Search projects, inspect a project,
//!   list its versions (optionally for a specific Minecraft version) and
//!   download version files with sha512 verification.
//! - [`curseforge`]: the CurseForge API (<https://api.curseforge.com>) —
//!   the app's second mod database. Needs an API key (`Settings`'s
//!   `curseforge_api_key`); without one the client reports itself
//!   unavailable and the app degrades gracefully to Modrinth-only.
//! - [`catalog`]: the unified view over both databases — concurrent
//!   multi-source search, source badges, dedupe and sorting, plus version
//!   resolution and install-ready download descriptors.
//! - [`link`]: recognises pasted Modrinth / CurseForge project links.
//! - [`ldtteam`]: the MineColonies authors' own download server.
//! - [`http`]: shared JSON GET that retries transient failures (gateway
//!   errors such as Cloudflare's 522, timeouts, rate limiting).

pub mod catalog;
pub mod compat;
pub mod curseforge;
pub mod http;
pub mod ldtteam;
pub mod link;
pub mod modrinth;
