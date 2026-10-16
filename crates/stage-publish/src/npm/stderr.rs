//! How an `npm publish` failure is read from npm's stderr.

/// Classify an `npm publish` stderr blob as transient (worth retrying) vs.
/// terminal: HTTP 5xx, ECONNRESET / ETIMEDOUT / EAI_AGAIN socket failures,
/// and `IDENTITY_TOKEN_READ_ERROR`, which is the npm CLI failing to fetch
/// its OIDC identity token from the GitHub Actions token endpoint. That
/// fetch is repeated per `npm publish`, and one of seven platform packages
/// in the v0.28.0 release lost it after the six before it had succeeded
/// through the same endpoint; the next attempt fetches a fresh token.
pub(crate) fn is_transient_npm_publish_stderr(stderr: &str) -> bool {
    let s = stderr.to_ascii_uppercase();
    s.contains("5XX")
        || s.contains("503")
        || s.contains("502")
        || s.contains("504")
        || s.contains("ECONNRESET")
        || s.contains("ETIMEDOUT")
        || s.contains("EAI_AGAIN")
        || s.contains("IDENTITY_TOKEN_READ_ERROR")
}

/// npm answers a second `npm publish` of a version it has ACCEPTED but not yet
/// made visible with `E409 … Cannot publish over previously staged version`.
/// A new version sits in that staged state while npm scans it, for minutes
/// and sometimes hours (`@tj-smith47/anodizer-linux-arm64-glibc@0.29.0`),
/// and `npm view` answers 404 the whole time, so the idempotency probe
/// cannot see it. The conflict is the registry saying the publish already
/// happened: re-asking cannot change it, and a token retry under the `auto`
/// fallback would only print the same answer under a louder warning.
pub(crate) fn is_staged_version_conflict(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("409") && s.contains("previously staged version")
}
