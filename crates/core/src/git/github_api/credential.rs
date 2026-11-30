//! The credential gh holds, and the proof a draft listing it made is complete.

use super::*;

/// The kind of credential gh holds, read from the prefix of the token
/// `gh auth token` prints; the token itself is neither kept nor printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GhCredential {
    /// `github_pat_`: a fine-grained personal access token.
    FineGrained,
    /// `ghs_`: an installation token (a GitHub App's, or Actions' `GITHUB_TOKEN`).
    Installation,
    /// `ghu_`: a GitHub App user-to-server token, limited to what both its
    /// user and the App may do.
    UserToServer,
    /// A classic personal access token (`ghp_`, or a 40-hex-digit token,
    /// read as the classic form GitHub issued before prefixes) or an OAuth
    /// token (`gho_`).
    Other,
    /// `ghr_`: a GitHub App refresh token, which GitHub takes only to renew
    /// a user-to-server token and refuses on every API call.
    Refresh,
    /// A token with no prefix anodizer knows (a GitHub Enterprise Server
    /// token, a newer format): what it grants cannot be named, so it is held
    /// to the record like a fine-grained token.
    Unnamed,
    /// `gh auth token` failed or printed nothing.
    Unknown,
}

impl GhCredential {
    /// Every kind, in the order the GitHub Releases page's credential table
    /// lists them.
    #[cfg(test)]
    pub(super) const ALL: [GhCredential; 7] = [
        GhCredential::Other,
        GhCredential::FineGrained,
        GhCredential::UserToServer,
        GhCredential::Installation,
        GhCredential::Refresh,
        GhCredential::Unnamed,
        GhCredential::Unknown,
    ];

    /// The token prefixes that name this kind.
    pub(super) fn prefixes(self) -> &'static [&'static str] {
        match self {
            GhCredential::FineGrained => &["github_pat_"],
            GhCredential::Installation => &["ghs_"],
            GhCredential::UserToServer => &["ghu_"],
            GhCredential::Other => &["ghp_", "gho_"],
            GhCredential::Refresh => &["ghr_"],
            GhCredential::Unnamed | GhCredential::Unknown => &[],
        }
    }

    /// The kind of `token` (trimmed), `Unknown` for none or a blank one.
    pub(super) fn of(token: Option<&str>) -> Self {
        let Some(t) = token.map(str::trim).filter(|t| !t.is_empty()) else {
            return GhCredential::Unknown;
        };
        let legacy_classic = t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit());
        if legacy_classic {
            return GhCredential::Other;
        }
        [
            GhCredential::FineGrained,
            GhCredential::Installation,
            GhCredential::UserToServer,
            GhCredential::Other,
            GhCredential::Refresh,
        ]
        .into_iter()
        .find(|kind| kind.prefixes().iter().any(|p| t.starts_with(p)))
        .unwrap_or(GhCredential::Unnamed)
    }

    /// Whether a listing read with this kind of token is proof only through
    /// the release run's record of the same token's listing: a fine-grained
    /// or user-to-server grant can hide drafts its user's role shows, and a
    /// token of no known prefix, or none at all, is held to the same record.
    pub(super) fn proved_by_its_draft_listing(self) -> bool {
        matches!(
            self,
            GhCredential::FineGrained
                | GhCredential::UserToServer
                | GhCredential::Unnamed
                | GhCredential::Unknown
        )
    }

    /// The kind as a recorded fingerprint names it.
    pub(super) fn label(self) -> &'static str {
        match self {
            GhCredential::FineGrained => "fine-grained personal access token",
            GhCredential::Installation => "installation token",
            GhCredential::UserToServer => "GitHub App user-to-server token",
            GhCredential::Other => "classic or OAuth token",
            GhCredential::Refresh => "GitHub App refresh token",
            GhCredential::Unnamed => "token of no known kind",
            GhCredential::Unknown => "no token",
        }
    }
}

/// The token gh holds (`gh auth token`, trimmed), or what gh did instead
/// of printing one: it printed nothing, it failed (its exit and its own
/// error, redacted), or it could not be started.
pub(super) fn gh_auth_token<G: GhProgram + ?Sized>(gh_binary: &G) -> Result<String, String> {
    let mut cmd = gh_command(gh_binary, None);
    cmd.args(["auth", "token"]);
    match cmd.recorded_output() {
        Ok(out) if out.status.success() => {
            let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if token.is_empty() {
                Err("gh auth token printed nothing".to_string())
            } else {
                Ok(token)
            }
        }
        Ok(out) => {
            let exit = crate::text::exit_text(out.status.code());
            let stderr = String::from_utf8_lossy(&out.stderr);
            let said = redact_gh_stderr(stderr.trim(), gh_binary.token());
            Err(if said.is_empty() {
                format!("gh auth token printed no token ({exit})")
            } else {
                format!("gh auth token printed no token ({exit}: {said})")
            })
        }
        Err(e) => Err(format!("gh auth token could not be run: {e:#}")),
    }
}

/// Whether gh holds a login for its host: `gh auth token` printed a
/// token. A rollback that runs through gh with no token of its own
/// authenticates with that login.
pub fn gh_holds_a_login<G: GhProgram + ?Sized>(gh_binary: &G) -> bool {
    gh_auth_token(gh_binary).is_ok()
}

pub(super) fn token_sha256(token: &str) -> String {
    use sha2::Digest;
    crate::hashing::hex_lower(&sha2::Sha256::digest(token.trim().as_bytes()))
}

/// The fingerprint a release run records for the token that read its
/// releases listing: the SHA-256 of the trimmed token and its kind, so a
/// later rollback can tell whether gh holds the same token without the
/// token being kept.
pub fn credential_fingerprint(token: &str) -> crate::publish_evidence::CredentialFingerprint {
    crate::publish_evidence::CredentialFingerprint {
        sha256: token_sha256(token),
        kind: GhCredential::of(Some(token)).label().to_string(),
    }
}

/// The fingerprint a release run records beside its draft listing for
/// `token`: only for the kinds whose rollback reads it (fine-grained,
/// user-to-server, a token of no known prefix). An installation token
/// expires within an hour (Actions' `GITHUB_TOKEN` when its job ends) and is
/// proved by `permissions.push`, and a classic or OAuth token is proved by
/// its role, so their hash is not kept.
pub fn draft_listing_fingerprint(
    token: &str,
) -> Option<crate::publish_evidence::CredentialFingerprint> {
    GhCredential::of(Some(token))
        .proved_by_its_draft_listing()
        .then(|| credential_fingerprint(token))
}

/// The order the release takes a repository's GitHub token in, as the
/// GitHub Releases and Promote pages list it and the rollback remedy names
/// it.
pub const REPOSITORY_TOKEN_ORDER: [&str; 3] = [
    "the crate's own `release.github.token`",
    "the `release.github.token` of another crate whose `release.github` names the same repository",
    "the run token: `--token`, then `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`, then the GitHub token file",
];

/// Where a rollback gets the token the release used, for a release on
/// `host` (`None` is github.com): the rollback takes the token in
/// [`REPOSITORY_TOKEN_ORDER`], as the release did, and hands it to gh in the
/// first variable gh reads for that host ([`gh_token_vars`](crate::git::gh_token_vars)); with none of
/// them set, gh reads its own variables, then its login for the host.
pub fn rollback_token_remedy(host: Option<&str>) -> String {
    let order: Vec<String> = REPOSITORY_TOKEN_ORDER
        .iter()
        .map(|item| item.replace('`', ""))
        .collect();
    let [first, second] = super::super::gh_cli::gh_token_vars(host);
    let on = match host {
        Some(h) if super::super::gh_cli::gh_host_is_enterprise(h) => format!(" for {h}"),
        _ => String::new(),
    };
    format!(
        "give the rollback the token that released, in the order the release read it ({}): \
         the rollback hands it to gh as {first}{on}, and with none of them set gh reads \
         {first}, then {second}, then its own login{on}; or confirm the release is gone and \
         pass --force",
        order.join(", else ")
    )
}

/// Proof that a fine-grained, user-to-server or unnamed credential sees the
/// draft releases: a release run recorded that its token's listing held its
/// own release while it was a draft, and `live`, the SHA-256 of the token gh
/// holds, is that record's token. A `false` from another token does not
/// veto it. The hashes are compared and never printed.
pub(super) fn recorded_draft_listing(
    owner: &str,
    repo: &str,
    host: Option<&str>,
    credential: GhCredential,
    live: Result<&str, &str>,
    recorded: &crate::publish_evidence::DraftListingRecords,
) -> Result<()> {
    let unread = live.err();
    let live = live.ok();
    let listings = &recorded.listings;
    let same_token = |l: &crate::publish_evidence::DraftListing| {
        l.by.as_ref()
            .is_some_and(|by| live == Some(by.sha256.as_str()))
    };
    if listings.iter().any(|l| same_token(l) && l.held) {
        return Ok(());
    }
    let kind = match credential {
        GhCredential::FineGrained => {
            "is a fine-grained personal access token, whose own repository grant can hide \
             draft releases its user's role shows"
        }
        GhCredential::UserToServer => {
            "is a GitHub App user-to-server token, which sees only what both its user and \
             the App may see"
        }
        GhCredential::Unnamed => {
            "has a prefix anodizer does not know (a GitHub Enterprise Server token or a newer \
             token format), so what it grants cannot be named"
        }
        _ => &format!(
            "could not be named, as {}",
            unread.unwrap_or("gh auth token printed no token")
        ),
    };
    let fingerprinted = listings.iter().any(|l| l.by.is_some());
    if live.is_none() && fingerprinted {
        bail!(
            "{}, so there is no token to compare with the run's draft listing on \
             {owner}/{repo}, and the listing cannot be shown to hold draft releases; {}",
            unread.unwrap_or("gh auth token printed no token"),
            rollback_token_remedy(host)
        );
    }
    if !listings.iter().any(same_token) {
        let mut others: Vec<&str> = listings
            .iter()
            .filter_map(|l| l.by.as_ref().map(|by| by.kind.as_str()))
            .collect();
        others.sort_unstable();
        others.dedup();
        if !others.is_empty() {
            bail!(
                "the credential gh holds {kind}, and the run's draft listing on {owner}/{repo} \
                 was proved with a different token ({}), so the listing cannot be shown to hold \
                 draft releases; {}",
                others.join(", "),
                rollback_token_remedy(host)
            );
        }
    }
    let record = if listings.is_empty() {
        if let Some(other) = recorded.recorded_under.as_deref() {
            bail!(
                "the credential gh holds {kind}, and the release run recorded its draft listing \
                 under {other}, not {owner}/{repo} (the repository was renamed, or the release \
                 went to a repository origin does not name), so the listing cannot be shown to \
                 hold draft releases; run the rollback from a checkout whose origin is {other}, \
                 or confirm the release is gone and pass --force"
            );
        }
        "no release run recorded whether its token's listing held its own draft"
    } else if listings.iter().any(same_token) || listings.iter().all(|l| !l.held) {
        "the release run recorded that its token's listing of the releases did not hold its \
         own draft"
    } else {
        "the release run recorded no token it can compare beside its draft listing (the \
         release ran with an installation, classic or OAuth token, whose hash is not kept, or \
         wrote its record before the token was kept)"
    };
    bail!(
        "the credential gh holds {kind}, and {record} on {owner}/{repo}, so the listing \
         cannot be shown to hold draft releases"
    )
}

/// Proof that the credential gh holds can push: its login's collaborator
/// permission on the repository is `admin`, `maintain` or `write`. A
/// credential with no login passes when the repository answered
/// `permissions.push = true` (`pushes`) and it is named an installation
/// token, by its `ghs_` prefix or by `GET /user` answering "Resource not
/// accessible by integration"; any other 403 proves nothing.
pub(super) fn collaborator_can_push<G: GhProgram + ?Sized>(
    gh_binary: &G,
    owner: &str,
    repo: &str,
    pushes: bool,
    credential: GhCredential,
) -> Result<()> {
    let cannot_tell = |why: String| {
        let answered = if pushes {
            "permissions.push = true"
        } else {
            "no permissions"
        };
        anyhow::anyhow!(
            "GET /repos/{owner}/{repo} answered {answered}, and {why}, so the listing \
             cannot be shown to hold draft releases"
        )
    };
    let installation = |e: &anyhow::Error| {
        credential == GhCredential::Installation
            || format!("{e:#}").contains("Resource not accessible by integration")
    };
    let login = match gh_api_get_with_binary(gh_binary, "/user", None) {
        Ok(user) => user
            .get("login")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| cannot_tell("GET /user answered no login".to_string()))?,
        Err(e) if pushes && github_http_status(&e) == Some(403) && installation(&e) => {
            return Ok(());
        }
        Err(e) if github_http_status(&e) == Some(403) && !installation(&e) => {
            return Err(cannot_tell(format!(
                "GET /user answered 403 without naming an installation token (a rate limit \
                 or an SSO enforcement answers 403 too): {e:#}"
            )));
        }
        Err(e) => {
            return Err(cannot_tell(format!(
                "the credential has no user login (an installation token has none): {e:#}"
            )));
        }
    };
    let endpoint = format!("/repos/{owner}/{repo}/collaborators/{login}/permission");
    let answer = gh_api_get_with_binary(gh_binary, &endpoint, None)
        .map_err(|e| cannot_tell(format!("GET {endpoint} failed: {e:#}")))?;
    let role = answer
        .get("role_name")
        .or_else(|| answer.get("permission"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("absent");
    if matches!(role, "admin" | "maintain" | "write") {
        Ok(())
    } else {
        bail!(
            "the credential gh holds cannot push to {owner}/{repo} (GET {endpoint} answered \
             {role}), so its listing would leave out draft releases"
        )
    }
}
