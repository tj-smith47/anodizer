//! Reading the text of an asset a live release holds.

use anodizer_core::http::{UPLOAD_POLICY, request_limit};
use anyhow::{Context as _, Result};

/// The most a live asset read takes: a combined checksums file of a large
/// release is well under a megabyte, so a longer answer is no checksums file.
pub(crate) const LIVE_ASSET_CAP: u64 = 16 * 1024 * 1024;

/// Redirects followed before a read gives up; GitHub sends one, to its
/// storage host.
const MAX_REDIRECTS: usize = 5;

/// Where the bytes of a live asset are read from.
#[derive(Debug, Clone)]
pub(crate) struct LiveAssetSource {
    /// The URL the forge serves the bytes from.
    pub(crate) url: String,
    /// The header that authenticates the read, sent only to the host of
    /// `url`: a redirect to another host (GitHub's storage, a GitLab object
    /// store) carries no credential.
    pub(crate) auth: Option<(&'static str, String)>,
}

/// Read the asset `name` from `source` as text, under the upload policy's
/// deadline for its size and refusing an answer over [`LIVE_ASSET_CAP`].
///
/// Blocking: an async caller runs it through `spawn_blocking`.
pub(crate) fn read_live_text(source: &LiveAssetSource, name: &str) -> Result<String> {
    let client = UPLOAD_POLICY
        .blocking_builder(request_limit::RELEASE_LIVE_ASSET)
        .configure(|b| b.redirect(reqwest::redirect::Policy::none()))
        .build()
        .context("release: build the client that reads a live asset")?;
    let origin = origin_of(&source.url);
    let mut url = source.url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut request = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/octet-stream");
        if let Some((header, value)) = &source.auth
            && origin.is_some()
            && origin_of(&url) == origin
        {
            request = request.header(*header, value);
        }
        let download = client
            .download(request)
            .with_context(|| format!("release: read '{name}' from the live release"))?;
        let status = download.status();
        if status.is_redirection() {
            let location = download
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .with_context(|| {
                    format!("release: read '{name}': HTTP {status} names no location")
                })?;
            url = reqwest::Url::parse(&url)
                .and_then(|base| base.join(location))
                .with_context(|| format!("release: read '{name}': the redirect is no URL"))?
                .to_string();
            continue;
        }
        if !status.is_success() {
            anyhow::bail!("release: read '{name}' from the live release: HTTP {status}");
        }
        let mut body = Vec::new();
        let read = download
            .read_to(&mut body, LIVE_ASSET_CAP)
            .with_context(|| format!("release: read '{name}' from the live release"))?;
        if read > LIVE_ASSET_CAP {
            anyhow::bail!(
                "release: '{name}' on the live release is longer than {LIVE_ASSET_CAP} bytes, \
                 so it is no checksums file this run wrote"
            );
        }
        return String::from_utf8(body)
            .with_context(|| format!("release: '{name}' on the live release is not UTF-8 text"));
    }
    anyhow::bail!(
        "release: read '{name}' from the live release: more than {MAX_REDIRECTS} redirects"
    )
}

/// `scheme://host:port` of `url`, `None` when it does not parse.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    Some(format!(
        "{}://{}:{}",
        parsed.scheme(),
        parsed.host_str()?.to_ascii_lowercase(),
        parsed.port_or_known_default()?
    ))
}

#[cfg(test)]
mod tests;
