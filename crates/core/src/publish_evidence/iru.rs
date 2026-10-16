//! Evidence the Iru publisher records: one entry per Custom App it created,
//! updated or found already in place.

use serde::{Deserialize, Serialize};

/// What the run did to an Iru Custom App library item. The default is
/// [`IruMode::Existing`], the one a rollback leaves alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IruMode {
    /// The run created the library item; a rollback deletes it.
    Created,
    /// The run pointed an existing library item at a new file; a rollback
    /// points it back at the file it held before.
    Updated,
    /// The library item already held this exact file; the run changed
    /// nothing and a rollback leaves it alone.
    #[default]
    Existing,
}

/// Operator-public snapshot of one Custom App upload. Stored in
/// [`IruExtra::iru_targets`].
///
/// **CREDENTIAL CONTRACT**: no token field. The rollback resolves the API
/// token again from `iru.api_token`, then `IRU_API_TOKEN`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IruTargetSnapshot {
    /// Per-target label, `<name> (<library item id>)`, for log lines.
    pub target: String,
    /// Iru API base URL, without a trailing `/`, as
    /// [`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded) keeps
    /// it.
    pub url: String,
    /// Whether a secret value was rendered into `url`. A record written
    /// before the field existed reads `true`, so its URL prints as its
    /// origin alone.
    #[serde(default = "super::carries_secret_by_default")]
    pub url_carries_secret: bool,
    /// ID of the Custom App library item.
    pub library_item_id: String,
    /// Name of the Custom App.
    pub name: String,
    /// File name of the uploaded artifact.
    pub artifact: String,
    /// sha256 of the uploaded file, lowercase hex.
    pub sha256: String,
    /// Whether the run created, updated or only found the item.
    pub mode: IruMode,
    /// The `file_key` the item held before an update, which a rollback
    /// restores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_file_key: Option<String>,
    /// The name the item had before an update that changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_name: Option<String>,
    /// Where the token came from: the variable NAME (`IRU_API_TOKEN`) or
    /// `iru.api_token`. NEVER the token VALUE.
    pub api_token_env_var: String,
}

crate::redact::debug_redacted!(IruTargetSnapshot {
    target,
    url_carries_secret,
    library_item_id,
    name,
    artifact,
    sha256,
    mode,
    previous_file_key,
    previous_name,
    api_token_env_var,
} redact { url });

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for IruTargetSnapshot {
    fn default() -> Self {
        Self {
            target: Default::default(),
            url: Default::default(),
            url_carries_secret: super::carries_secret_by_default(),
            library_item_id: Default::default(),
            name: Default::default(),
            artifact: Default::default(),
            sha256: Default::default(),
            mode: Default::default(),
            previous_file_key: Default::default(),
            previous_name: Default::default(),
            api_token_env_var: Default::default(),
        }
    }
}

impl IruTargetSnapshot {
    /// The API base URL as rendered, for a request: the recorded template rendered
    /// again against `vars`
    /// ([`render_recorded_url`](crate::template::render_recorded_url)).
    pub fn api_url(
        &self,
        vars: &crate::template::TemplateVars,
    ) -> anyhow::Result<crate::http::RenderedUrl> {
        crate::template::render_recorded_url(&self.url, self.url_carries_secret, vars)
    }

    /// The API base URL as a message prints it
    /// ([`RenderedUrl::display_recorded`](crate::http::RenderedUrl::display_recorded)).
    pub fn shown_url(&self) -> String {
        crate::http::RenderedUrl::display_recorded(&self.url, self.url_carries_secret)
    }
}

/// Typed `extra` payload of the Iru publisher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IruExtra {
    /// One entry per Custom App the run created, updated or found.
    pub iru_targets: Vec<IruTargetSnapshot>,
}
