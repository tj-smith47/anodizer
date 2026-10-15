use super::*;

/// The limit of every Gitea API call, and the least time an asset upload
/// is given.
pub(crate) const GITEA_REQUEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Build a [`reqwest::Client`] configured for Gitea API access.
///
/// - `token`: the GITEA_TOKEN value.
/// - `skip_tls_verify`: when true, disable TLS certificate verification.
///
/// Gitea uses `Authorization: token {value}` for all API requests.
pub(crate) fn build_gitea_client(token: &str, skip_tls_verify: bool) -> Result<Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("token {}", token))
            .context("gitea: invalid token value for Authorization header")?,
    );

    // The limit bounds the API calls; an asset upload sets a deadline that
    // grows with the file.
    let builder = anodizer_core::http::UPLOAD_POLICY
        .async_builder(GITEA_REQUEST_LIMIT)
        .default_headers(headers)
        .danger_accept_invalid_certs(skip_tls_verify);

    builder.build().context("gitea: build HTTP client")
}
