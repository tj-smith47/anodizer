//! Calls to the Iru API and to the pre-signed S3 location it hands out.
//!
//! | Call | Retries on |
//! |---|---|
//! | `POST /api/v1/library/custom-apps/upload` | transport errors, 5xx, 429 (with `Retry-After`) |
//! | `POST <post_url>` (multipart, no `Authorization`) | transport errors, 5xx, 429 |
//! | `POST /api/v1/library/custom-apps` | 503 and 429 only: a create is not idempotent |
//! | `PATCH /api/v1/library/custom-apps/<id>` | transport errors, 5xx, 429 (with `Retry-After`) |
//! | `GET`, `DELETE` | transport errors, 5xx, 429 |

use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use anodizer_core::log::StageLogger;
use anodizer_core::redact::redact_bearer_tokens;
use anodizer_core::retry::{
    HttpError, RetryLog, RetryPolicy, SuccessClass, http_status, rate_limit_retry_after,
    retry_http_blocking_deadline, retry_sync_deadline,
};
use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

/// Path of the Custom App collection under the API base URL.
pub(crate) const CUSTOM_APPS: &str = "/api/v1/library/custom-apps";

/// Request timeout for API calls. The S3 upload streams a whole installer,
/// so it gets [`UPLOAD_TIMEOUT`] instead.
const API_TIMEOUT: Duration = Duration::from_secs(60);

/// Request timeout for the S3 upload.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The pre-signed upload location step 1 returns.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UploadTicket {
    /// Where the file is POSTed.
    #[serde(default)]
    pub post_url: String,
    /// Form fields S3 requires before the file. Holds a session token and a
    /// signature, so it is never logged.
    #[serde(default)]
    pub post_data: serde_json::Map<String, serde_json::Value>,
    /// The key that names the uploaded file to the create or update call.
    #[serde(default)]
    pub file_key: String,
}

/// A library item, as the create, update and get calls return it.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CustomApp {
    /// Library item ID.
    #[serde(default)]
    pub id: String,
    /// Custom App name.
    #[serde(default)]
    pub name: String,
    /// The key of the file the item installs.
    #[serde(default)]
    pub file_key: Option<String>,
    /// sha256 of that file, when the API reports it.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// One page of the Custom App listing.
#[derive(Debug, Deserialize)]
struct Page {
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    results: Vec<CustomApp>,
}

/// An authenticated client for one Iru tenant.
pub(crate) struct IruApi<'a> {
    client: reqwest::blocking::Client,
    upload_client: reqwest::blocking::Client,
    base: String,
    token: String,
    policy: RetryPolicy,
    deadline: Option<Instant>,
    log: &'a StageLogger,
}

/// The error text of a non-success response, GoReleaser's wording.
fn status_text(status: reqwest::StatusCode, body: &str) -> String {
    format!(
        "got status code {}: {}",
        status.as_u16(),
        redact_bearer_tokens(body.trim())
    )
}

/// A non-success response as an error carrying a 429's wait, retried when
/// `retriable` accepts its status.
fn status_error(
    resp: reqwest::blocking::Response,
    retriable: fn(u16) -> bool,
) -> ControlFlow<anyhow::Error, anyhow::Error> {
    let status = resp.status();
    let retry_after = rate_limit_retry_after(status.as_u16(), resp.headers());
    let body = resp.text().unwrap_or_default();
    let err = anyhow::Error::new(
        HttpError::new(
            std::io::Error::other(status_text(status, &body)),
            status.as_u16(),
        )
        .with_retry_after(retry_after),
    );
    if retriable(status.as_u16()) {
        ControlFlow::Continue(err)
    } else {
        ControlFlow::Break(err)
    }
}

/// `true` for 200 and 201, the two statuses Iru answers a save with.
fn saved(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 200 | 201)
}

impl<'a> IruApi<'a> {
    /// A client for the API at `base` (no trailing `/`), authenticating with
    /// `token`.
    pub(crate) fn new(
        base: &str,
        token: &str,
        policy: RetryPolicy,
        deadline: Option<Instant>,
        log: &'a StageLogger,
    ) -> Result<Self> {
        Ok(Self {
            client: anodizer_core::http::blocking_client(API_TIMEOUT)?,
            upload_client: anodizer_core::http::blocking_client(UPLOAD_TIMEOUT)?,
            base: base.to_string(),
            token: token.to_string(),
            policy,
            deadline,
            log,
        })
    }

    fn item_url(&self, id: &str) -> String {
        format!(
            "{}{CUSTOM_APPS}/{}",
            self.base,
            anodizer_core::url::percent_encode_path_segment(id)
        )
    }

    /// Step 1: ask for a pre-signed upload location for `file_name`.
    pub(crate) fn init_upload(&self, file_name: &str) -> Result<UploadTicket> {
        let url = format!("{}{CUSTOM_APPS}/upload", self.base);
        let body = serde_json::json!({ "name": file_name });
        let (status, text) = retry_http_blocking_deadline(
            RetryLog::new("iru upload init", self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            SuccessClass::Strict,
            |_| {
                self.client
                    .post(&url)
                    .bearer_auth(&self.token)
                    .json(&body)
                    .send()
            },
            status_text,
        )?;
        if !saved(status) {
            bail!("{}", status_text(status, &text));
        }
        let ticket: UploadTicket =
            serde_json::from_str(&text).context("invalid upload response")?;
        if ticket.post_url.is_empty() || ticket.file_key.is_empty() {
            bail!("invalid upload response: missing post_url or file_key");
        }
        Ok(ticket)
    }

    /// Step 2: send the file to the pre-signed location, every `post_data`
    /// field first and the file last, with a `Content-Length` (S3 answers
    /// 411 to a chunked body) and no `Authorization` header.
    pub(crate) fn upload_file(&self, ticket: &UploadTicket, path: &Path, name: &str) -> Result<()> {
        retry_sync_deadline(
            RetryLog::new("iru file upload", self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            |_| {
                let file = std::fs::File::open(path)
                    .with_context(|| format!("open {}", path.display()))
                    .map_err(ControlFlow::Break)?;
                let len = file
                    .metadata()
                    .with_context(|| format!("stat {}", path.display()))
                    .map_err(ControlFlow::Break)?
                    .len();
                let mut form = reqwest::blocking::multipart::Form::new();
                for (key, value) in &ticket.post_data {
                    let value = match value {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    form = form.text(key.clone(), value);
                }
                let part = reqwest::blocking::multipart::Part::reader_with_length(file, len)
                    .file_name(name.to_string());
                form = form.part("file", part);
                let resp = self
                    .upload_client
                    .post(&ticket.post_url)
                    .multipart(form)
                    .send()
                    .map_err(|e| {
                        ControlFlow::Continue(anyhow::Error::new(HttpError::from_response(e, None)))
                    })?;
                if resp.status().is_success() {
                    return Ok(());
                }
                Err(status_error(
                    resp,
                    anodizer_core::retry::status_is_retriable,
                ))
            },
        )
    }

    /// Step 3, create: a new library item. Only 503 ("upload still being
    /// processed") and 429 are retried, since a create that reached Iru
    /// cannot be repeated safely.
    pub(crate) fn create(&self, form: &[(String, String)]) -> Result<CustomApp> {
        let url = format!("{}{CUSTOM_APPS}", self.base);
        retry_sync_deadline(
            RetryLog::new("iru create", self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            |_| {
                let resp = self
                    .client
                    .post(&url)
                    .bearer_auth(&self.token)
                    .form(form)
                    .send()
                    .map_err(|e| ControlFlow::Break(anyhow::Error::new(e)))?;
                let status = resp.status();
                if saved(status) {
                    let text = resp
                        .text()
                        .map_err(|e| ControlFlow::Break(anyhow::Error::new(e)))?;
                    return Ok(text);
                }
                Err(status_error(resp, |code| matches!(code, 503 | 429)))
            },
        )
        .and_then(|text| parse_saved(&text))
    }

    /// Step 3, update: point the library item `id` at a new file and send
    /// the configured fields.
    pub(crate) fn patch(&self, id: &str, form: &[(String, String)]) -> Result<CustomApp> {
        let url = self.item_url(id);
        let (status, text) = retry_http_blocking_deadline(
            RetryLog::new("iru update", self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            SuccessClass::Strict,
            |_| {
                self.client
                    .patch(&url)
                    .bearer_auth(&self.token)
                    .form(form)
                    .send()
            },
            status_text,
        )?;
        if !saved(status) {
            bail!("{}", status_text(status, &text));
        }
        parse_saved(&text)
    }

    /// The library item `id`, or `None` when Iru answers 404.
    pub(crate) fn get(&self, id: &str) -> Result<Option<CustomApp>> {
        let url = self.item_url(id);
        match self.get_text(&url, "iru get") {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .with_context(|| format!("invalid response from {url}")),
            Err(e) if http_status(&e) == 404 => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every Custom App in the library, following `next` across pages.
    /// A `next` link outside the API base is refused, so the token is never
    /// sent to another host.
    pub(crate) fn list(&self) -> Result<Vec<CustomApp>> {
        let mut url = format!("{}{CUSTOM_APPS}", self.base);
        let mut items = Vec::new();
        loop {
            let text = self.get_text(&url, "iru list")?;
            let page: Page = serde_json::from_str(&text)
                .with_context(|| format!("invalid response from {url}"))?;
            items.extend(page.results);
            match page.next.filter(|n| !n.is_empty()) {
                Some(next) if next.starts_with(&self.base) => url = next,
                Some(next) => bail!("the listing links to {next}, outside {}", self.base),
                None => return Ok(items),
            }
        }
    }

    /// Delete the library item `id`. `Ok(false)` when it was already gone.
    pub(crate) fn delete(&self, id: &str) -> Result<bool> {
        let url = self.item_url(id);
        let result = retry_http_blocking_deadline(
            RetryLog::new("iru delete", self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            SuccessClass::Strict,
            |_| self.client.delete(&url).bearer_auth(&self.token).send(),
            status_text,
        );
        match result {
            Ok(_) => Ok(true),
            Err(e) if http_status(&e) == 404 => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn get_text(&self, url: &str, label: &str) -> Result<String> {
        retry_http_blocking_deadline(
            RetryLog::new(label, self.log),
            &self.policy.with_idempotent_minimum(),
            self.deadline,
            SuccessClass::Strict,
            |_| {
                self.client
                    .get(url)
                    .bearer_auth(&self.token)
                    .header("Accept", "application/json")
                    .send()
            },
            status_text,
        )
        .map(|(_, text)| text)
    }
}

/// The `{id, name}` body of a successful save.
fn parse_saved(text: &str) -> Result<CustomApp> {
    let app: CustomApp =
        serde_json::from_str(text).map_err(|e| anyhow!("invalid save response: {e}"))?;
    if app.id.is_empty() {
        bail!("invalid save response: missing id");
    }
    Ok(app)
}
