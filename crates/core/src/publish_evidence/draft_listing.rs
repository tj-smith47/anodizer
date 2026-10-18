use serde::{Deserialize, Serialize};

/// The token a release run read its releases listing with, named without
/// the secret: the SHA-256 of the token in lowercase hex, and the kind of
/// token its prefix names (`fine-grained personal access token`,
/// `GitHub App user-to-server token`, …). A later `anodizer tag rollback`
/// compares the hash with the one of the token gh holds; neither the token
/// nor the hash is ever printed, so `Debug` shows the kind alone.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CredentialFingerprint {
    pub sha256: String,
    pub kind: String,
}

impl std::fmt::Debug for CredentialFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialFingerprint")
            .field("sha256", &"<redacted>")
            .field("kind", &self.kind)
            .finish()
    }
}

/// What a release run learned about its token's releases listing while the
/// release was a draft: whether the listing held the draft, and the token
/// that read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftListing {
    pub held: bool,
    /// `None` on a record written before the token was recorded.
    pub by: Option<CredentialFingerprint>,
}

impl super::GithubReleaseTargetSnapshot {
    /// The recorded listing answer, `None` when the run did not ask.
    pub fn draft_listing(&self) -> Option<DraftListing> {
        self.drafts_listed.map(|held| DraftListing {
            held,
            by: self.drafts_listed_by.clone(),
        })
    }

    /// Record `listing` on the target, both fields at once.
    pub fn set_draft_listing(&mut self, listing: Option<DraftListing>) {
        self.drafts_listed = listing.as_ref().map(|l| l.held);
        self.drafts_listed_by = listing.and_then(|l| l.by);
    }
}
