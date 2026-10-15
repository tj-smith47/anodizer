use super::*;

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

    // The 300 s limit bounds the API calls; an asset upload sets a deadline
    // that grows with the file.
    let builder = anodizer_core::http::UPLOAD_POLICY
        .async_builder(std::time::Duration::from_secs(300))
        .default_headers(headers)
        .danger_accept_invalid_certs(skip_tls_verify);

    builder.build().context("gitea: build HTTP client")
}
