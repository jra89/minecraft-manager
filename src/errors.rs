//! Friendly error mapping.
//!
//! Every fallible, user-facing operation (version fetch, file install,
//! mod download, server start, LLM request, backup) fails with a
//! technical error string (reqwest transport text, HTTP status, hash
//! mismatch, ...). The UI must never show that raw text as the main
//! message — instead [`friendly_error`] maps the raw text to a
//! short, friendly one-liner (the toast's message) while the full raw
//! text is kept for the toast's expandable detail line and `app.log`.

/// A user-facing error: a friendly one-line message plus whether a
/// retry is likely to help (transient network problems).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendlyError {
    /// The friendly one-line message (safe to show as-is).
    pub message: String,
    /// `true` for transient network-class failures where a retry makes
    /// sense.
    pub retryable: bool,
}

fn friendly(message: impl Into<String>, retryable: bool) -> FriendlyError {
    FriendlyError {
        message: message.into(),
        retryable,
    }
}

/// `true` when `raw` contains a standalone ASCII digit token equal to
/// `code` (e.g. "401" in "HTTP 401" — but not "4013" in a port number
/// like `127.0.0.1:4013`).
fn contains_status_code(raw: &str, code: &str) -> bool {
    raw.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == code)
}

/// Map a raw (technical) error message to a friendly one-liner.
///
/// The mapping is intentionally string-based: the app's error types are
/// many and cross-cutting (reqwest transport, Mojang/Modrinth/CurseForge
/// HTTP, Java, disk), and what matters for the UI is the *class* of the
/// failure. Order matters — the most specific rules run first (a
/// reqwest timeout also contains "error sending request", a Java
/// download failure mentions both "java" and "not found", ...).
pub fn friendly_error(raw: &str) -> FriendlyError {
    let lower = raw.to_lowercase();

    // 0) Out of disk space. The text is unmistakable, and file names in it
    //    must not match another rule.
    if lower.contains("not enough disk space")
        || lower.contains("not enough space on the disk")
        || lower.contains("no space left")
        || lower.contains("disk is full")
        || lower.contains("os error 28)")
    {
        return friendly("Not enough disk space", false);
    }

    // The built-in assistant names itself; its own wording beats the
    // generic rules (its start log can mention anything).
    if lower.contains("the built-in assistant") {
        return built_in_assistant(&lower);
    }

    // 1) Timeouts (a reqwest read timeout is also an "error sending
    //    request", so this must come before the transport rule).
    if lower.contains("timed out") || lower.contains("timeout") {
        return friendly("Timed out — try again", true);
    }

    // Rate limits, before the status codes: GitHub reports them as a 403.
    if lower.contains("rate limit") {
        return friendly("Too many requests — try again later", true);
    }

    // 2) Authentication (401/403 as standalone status-code tokens, plus
    //    the phrasing used by this app's typed LLM/CurseForge errors.
    //    Note: no bare "forbidden" keyword — the Windows
    //    connection-refused text contains "forbidden by its access
    //    permissions" and must not read as an auth failure.)
    if contains_status_code(raw, "401")
        || contains_status_code(raw, "403")
        || lower.contains("unauthorized")
        || lower.contains("api key rejected")
        || lower.contains("invalid api key")
        || (lower.contains("api key") && lower.contains("rejected"))
    {
        return friendly("Auth failed — check your API key in Settings", false);
    }

    // 3) Connection-level network failures. Covers reqwest transport
    //    text on Linux ("Connection refused (os error 111)", "failed to
    //    lookup address information: Name or service not known",
    //    "network is unreachable") and Windows ("...socket in a way
    //    forbidden... (os error 10061)", GetAddrInfoW) plus this app's
    //    "not reachable at <url>" phrasing.
    if lower.contains("connection refused")
        || lower.contains("connect error")
        || lower.contains("error sending request")
        || lower.contains("not reachable")
        || lower.contains("network is unreachable")
        || lower.contains("no route to host")
        || lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
        || lower.contains("getaddrinfo")
        || lower.contains("could not resolve")
        || lower.contains("dns error")
        || lower.contains("socket")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("remote end closed connection")
    {
        return friendly("No internet connection or server unreachable", true);
    }

    // 4) Downloaded-file verification failures (the file is re-downloadable).
    if lower.contains("sha1 mismatch")
        || lower.contains("sha512 mismatch")
        || lower.contains("hash mismatch")
        || lower.contains("checksum")
        || lower.contains("corrupt")
    {
        return friendly(
            "Downloaded file failed verification — retry to re-download",
            true,
        );
    }

    // 5) Java missing (usually a failed automatic download, i.e. network).
    if lower.contains("java") && lower.contains("not found") {
        return friendly(
            "Java is missing — the automatic download probably failed; retry",
            true,
        );
    }

    // 6) Not found (404s, missing files/versions).
    if contains_status_code(raw, "404")
        || lower.contains("not found")
        || lower.contains("no such file")
        || lower.contains("not exist")
    {
        return friendly("Not found — it may have been removed or renamed", false);
    }

    // 7) Anything else.
    friendly("Something went wrong", false)
}

fn built_in_assistant(lower: &str) -> FriendlyError {
    if lower.contains("not downloaded") {
        friendly("The built-in assistant is not downloaded yet", false)
    } else if lower.contains("not available") {
        friendly(
            "The built-in assistant does not run on this computer",
            false,
        )
    } else if lower.contains("did not get ready") {
        friendly(
            "The built-in assistant took too long to start — try again",
            true,
        )
    } else {
        friendly(
            "The built-in assistant could not start — see the details",
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_refused_maps_to_no_internet() {
        // Linux reqwest transport text.
        let e = friendly_error(
            "error sending request for url (http://127.0.0.1:9/v1/chat/completions): \
             client error (Connect), tcp connect error: Connection refused (os error 111)",
        );
        assert_eq!(e.message, "No internet connection or server unreachable");
        assert!(e.retryable);
    }

    #[test]
    fn windows_connection_refused_maps_to_no_internet() {
        let e = friendly_error(
            "error sending request for url (https://api.modrinth.com/v2/search): \
             client error (Connect), tcp connect error: An attempt was made to access a \
             socket in a way forbidden by its access permissions (os error 10061)",
        );
        assert_eq!(e.message, "No internet connection or server unreachable");
        assert!(e.retryable);
    }

    #[test]
    fn dns_failure_maps_to_no_internet() {
        let e = friendly_error(
            "error sending request for url (https://piston-meta.mojang.com): client error \
             (Connect), dns error: failed to lookup address information: Name or service \
             not known",
        );
        assert_eq!(e.message, "No internet connection or server unreachable");
        assert!(e.retryable);
    }

    #[test]
    fn app_reachable_phrasing_maps_to_no_internet() {
        let e = friendly_error("LLM server not reachable at http://127.0.0.1:11434/v1");
        assert_eq!(e.message, "No internet connection or server unreachable");
        assert!(e.retryable);
    }

    #[test]
    fn auth_errors_map_to_check_api_key() {
        for raw in [
            "API key rejected by the LLM server at http://localhost:11434/v1",
            "Modrinth API returned HTTP 401 for https://api.modrinth.com/v2/search",
            "CurseForge returned HTTP 403 for https://api.curseforge.com/v1/mods/search",
            "HTTP 403 Forbidden",
            "unauthorized",
        ] {
            let e = friendly_error(raw);
            assert_eq!(
                e.message, "Auth failed — check your API key in Settings",
                "{raw}"
            );
            assert!(!e.retryable, "{raw}");
        }
    }

    #[test]
    fn status_code_match_requires_whole_token() {
        // A port number containing the digits "401" is NOT an auth error.
        let e = friendly_error(
            "error sending request for url (http://127.0.0.1:4013/v1): client error (Connect)",
        );
        assert_eq!(e.message, "No internet connection or server unreachable");
    }

    #[test]
    fn timeouts_map_to_try_again() {
        for raw in [
            "https://example.com timed out after 120s",
            "error sending request for url (http://x): operation timed out",
            "request timeout",
        ] {
            let e = friendly_error(raw);
            assert_eq!(e.message, "Timed out — try again", "{raw}");
            assert!(e.retryable, "{raw}");
        }
    }

    #[test]
    fn timeouts_win_over_transport_text() {
        // A reqwest read timeout also contains "error sending request".
        let e = friendly_error("error sending request for url (http://x): operation timed out");
        assert_eq!(e.message, "Timed out — try again");
    }

    #[test]
    fn hash_mismatch_maps_to_corrupted() {
        for raw in [
            "sha512 mismatch for sodium.jar: expected ab12..., got cd34...",
            "sha1 mismatch for 1.21.11: expected 64bb..., got 0000...",
            "Checksum failed",
        ] {
            let e = friendly_error(raw);
            assert_eq!(
                e.message, "Downloaded file failed verification — retry to re-download",
                "{raw}"
            );
            assert!(e.retryable, "{raw}");
        }
    }

    #[test]
    fn java_not_found_maps_to_download_failed() {
        let e = friendly_error(
            "Java 21 not found (installed: none, system: none, auto-download failed)",
        );
        assert_eq!(
            e.message,
            "Java is missing — the automatic download probably failed; retry"
        );
        assert!(e.retryable);
    }

    #[test]
    fn not_found_maps_to_removed_or_renamed() {
        for raw in [
            "Mojang version 9.9.9 not found",
            "Modrinth API returned HTTP 404 for https://api.modrinth.com/v2/project/nope",
            "No such file or directory (os error 2)",
        ] {
            let e = friendly_error(raw);
            assert_eq!(
                e.message, "Not found — it may have been removed or renamed",
                "{raw}"
            );
            assert!(!e.retryable, "{raw}");
        }
    }

    #[test]
    fn disk_full_maps_to_not_enough_space() {
        for raw in [
            "No space left on device (os error 28)",
            "The disk is full",
            "could not copy timeout.jar: There is not enough space on the disk. (os error 112)",
        ] {
            let e = friendly_error(raw);
            assert_eq!(e.message, "Not enough disk space", "{raw}");
            assert!(!e.retryable, "{raw}");
        }
    }

    #[test]
    fn unknown_errors_get_the_generic_fallback() {
        for raw in ["", "a completely novel failure mode", "the moon is full"] {
            let e = friendly_error(raw);
            assert_eq!(e.message, "Something went wrong", "{raw}");
            assert!(!e.retryable, "{raw}");
        }
    }

    #[test]
    fn built_in_assistant_errors_get_their_own_wording() {
        let message = |raw: &str| friendly_error(raw).message;
        assert_eq!(
            message("the built-in assistant is not downloaded yet"),
            "The built-in assistant is not downloaded yet"
        );
        assert_eq!(
            message("the built-in assistant stopped while starting: vk error 404 not found"),
            "The built-in assistant could not start — see the details"
        );
        assert_eq!(
            message("the built-in assistant did not get ready within 180 seconds"),
            "The built-in assistant took too long to start — try again"
        );
        assert_eq!(
            message("the built-in assistant is not available for this computer"),
            "The built-in assistant does not run on this computer"
        );
        assert_eq!(
            message("the built-in assistant stopped while starting: No space left on device"),
            "Not enough disk space"
        );
    }

    #[test]
    fn real_error_shapes_from_this_app() {
        // LlmError::Timeout Display.
        assert_eq!(
            friendly_error("the LLM server at http://localhost:11434/v1 timed out after 120s")
                .message,
            "Timed out — try again"
        );
        // LlmError::ModelNotFound Display.
        let e = friendly_error(
            "model 'llama' not found at http://localhost:11434/v1 - check the model name",
        );
        assert_eq!(e.message, "Not found — it may have been removed or renamed");
        // LlmError::InvalidJson (server emitted HTML).
        let e = friendly_error(
            "invalid JSON from http://x: expected value at line 1 column 1 (body: <html>...)",
        );
        assert_eq!(e.message, "Something went wrong");
        // ServerFilesError::Sha1Mismatch Display.
        let e = friendly_error("sha1 mismatch for 1.21.11: expected 64bb6d..., got 9f86d0...");
        assert!(e.retryable);
    }
}
