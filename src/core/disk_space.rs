//! Keeps the disk from filling up: a full disk can damage worlds.

use std::io;
use std::path::Path;

use thiserror::Error;

use super::import::format_bytes;

/// The user is warned below this.
const LOW: u64 = 5 << 30;
/// Nothing large is written when it would leave less than this.
const RESERVE: u64 = 512 << 20;

#[derive(Debug, Error)]
#[error(
    "not enough disk space: this needs {}, and {} must stay free, but only {} is free",
    format_bytes(*.needed), format_bytes(RESERVE), format_bytes(*.free)
)]
struct NotEnoughSpace {
    needed: u64,
    free: u64,
}

/// Free bytes on the disk of `path`, which need not exist yet. `None` when
/// the system does not tell.
pub fn free(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|dir| dir.exists());
    let existing = existing.unwrap_or(Path::new("."));
    fs4::available_space(existing)
        .inspect_err(
            |err| tracing::warn!(path = %path.display(), error = %err, "free disk space unknown"),
        )
        .ok()
}

/// Whether so little is free that the user should know.
pub fn is_low(free: u64) -> bool {
    free < LOW
}

/// Whether `needed` bytes can be written while `free` are available. Writing
/// nothing is always possible: a full disk must not stop an installed game.
pub fn fits(needed: u64, free: u64) -> bool {
    let total = needed.checked_add(RESERVE);
    needed == 0 || total.is_some_and(|total| total <= free)
}

/// Fails when writing `needed` bytes to `path` would fill its disk. Call it
/// before writing; unknown free space is no reason to fail.
pub fn ensure(path: &Path, needed: u64) -> io::Result<()> {
    match free(path) {
        Some(free) if !fits(needed, free) => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            NotEnoughSpace { needed, free },
        )),
        _ => Ok(()),
    }
}

/// [`ensure`] for something that is written in any case, even when its size
/// is unknown.
pub fn ensure_file(path: &Path, size: Option<u64>) -> io::Result<()> {
    ensure(path, size.unwrap_or(0).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserve_stays_free() {
        assert!(fits(0, 0), "nothing to write");
        assert!(!fits(1, RESERVE));
        assert!(fits(RESERVE, 2 * RESERVE));
        assert!(!fits(u64::MAX, u64::MAX));
        assert!(is_low(LOW - 1) && !is_low(LOW));
    }

    #[test]
    fn missing_folders_are_measured_at_their_parent() {
        let dir = std::env::temp_dir();
        assert!(free(&dir.join("not/there/yet")).unwrap() > 0);
        assert!(free(Path::new("not-there-either")).unwrap() > 0);
    }

    #[test]
    fn the_error_names_the_numbers() {
        let err = ensure(&std::env::temp_dir(), 1 << 60).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        let text = err.to_string();
        assert!(text.contains("needs 1048576.0 TB, and 512.0 MB"), "{text}");
        let friendly = crate::errors::friendly_error(&text);
        assert_eq!(friendly.message, "Not enough disk space");
    }
}
