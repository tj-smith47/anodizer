use super::*;

/// The slug of the Cloudsmith user `key` authenticates as, read from
/// `GET {api_base}/user/self/`.
///
/// # Errors
///
/// The request fails, or the answer names no authenticated user.
pub(crate) fn key_user(
    client: &reqwest::blocking::Client,
    api_base: &str,
    key: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<String> {
    let url = format!("{api_base}/user/self/");
    let (_status, body) = retry_request(
        "user/self",
        "the API key's user",
        policy,
        deadline,
        log,
        || {
            client
                .get(&url)
                .header("Authorization", format!("token {key}"))
                .header("Accept", "application/json")
                .send()
        },
    )?;
    let parsed: serde_json::Value =
        serde_json::from_str(&body).context("cloudsmith: parse the /user/self/ answer")?;
    match (
        parsed
            .get("authenticated")
            .and_then(serde_json::Value::as_bool),
        parsed.get("slug").and_then(serde_json::Value::as_str),
    ) {
        (Some(true), Some(slug)) if !slug.is_empty() => Ok(slug.to_string()),
        _ => bail!("cloudsmith: GET /user/self/ names no authenticated user"),
    }
}

/// What the rollback learned about a package whose DELETE answered 404 or
/// 410.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PackageAbsence {
    /// The repository does not list it to the key that uploaded it.
    Absent,
    /// The repository still lists it.
    Listed,
    /// The repository does not list it, but nothing shows the key could
    /// see it; the text says why.
    Unproven(String),
}

/// Whether the package `target` names is gone, read from the repository's
/// package list (`?query=filename:<file>`) with `key`, and from whether
/// `key` authenticates as the user the upload recorded. Cloudsmith answers
/// 404 for a package in a repository the key cannot read, so a package
/// missing from the list is absent only when the key is the uploader's.
///
/// # Errors
///
/// The package list could not be read.
pub(crate) fn package_absence(
    client: &reqwest::blocking::Client,
    api_base: &str,
    target: &CloudsmithTarget,
    key: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<PackageAbsence> {
    let list_url = format!("{api_base}/packages/{}/{}/", target.org, target.repo);
    let query = format!("filename:{}", target.filename);
    let (_status, body) = retry_request(
        "packages/list",
        &target.filename,
        policy,
        deadline,
        log,
        || {
            client
                .get(&list_url)
                .query(&[("query", query.as_str()), ("page_size", "100")])
                .header("Authorization", format!("token {key}"))
                .header("Accept", "application/json")
                .send()
        },
    )?;
    if classify_cloudsmith_package_response(&body, &target.filename, "")?
        != CloudsmithPackageState::NotFound
    {
        return Ok(PackageAbsence::Listed);
    }
    let Some(uploader) = target.uploader.as_deref() else {
        return Ok(PackageAbsence::Unproven(
            "the record names no uploading user (it was written before anodizer recorded one)"
                .to_string(),
        ));
    };
    Ok(
        match key_user(client, api_base, key, policy, deadline, log) {
            Ok(user) if user == uploader => PackageAbsence::Absent,
            Ok(user) => PackageAbsence::Unproven(format!(
                "the key authenticates as '{user}', and the upload was made as '{uploader}'"
            )),
            Err(e) => PackageAbsence::Unproven(format!("reading the key's user failed ({e:#})")),
        },
    )
}
