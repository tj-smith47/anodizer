use super::*;

/// Create or update a Gitea release.
///
/// Checks whether a release already exists for the given tag
/// ([`find_release_by_tag`]). If it exists, applies mode-based body composition
/// (keep-existing / append / prepend / replace) and updates via PATCH. If it
/// does not exist, creates via POST.
///
/// Returns the numeric release ID (Gitea uses integer IDs).
///
/// `ctx.policy` is the user-configured `Config.retry` block (or default 10 ×
/// 10s × 5m cap) and `ctx.deadline` the invocation's wall-clock budget — every
/// HTTP call routes through [`retry_http_async_deadline`] so 5xx / 429 /
/// network-error responses retry with exponential backoff and stop once the
/// budget is spent.
pub(crate) async fn gitea_create_release(
    ctx: &GiteaCtx<'_>,
    spec: &GiteaReleaseSpec<'_>,
) -> Result<u64> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let GiteaReleaseSpec {
        tag,
        commit,
        name,
        body,
        draft,
        prerelease,
        release_mode,
    } = *spec;
    let api = api_url.trim_end_matches('/');
    let enc_owner = encode_segment(owner);
    let enc_repo = encode_segment(repo);

    // Gitea's `POST /repos/{owner}/{repo}/releases` requires non-empty
    // `tag_name`; `target_commitish` is required when the tag doesn't
    // already exist on the server (Gitea will create it at the given SHA).
    // Posting empty values comes back as a 422 (`tag_name is required` /
    // `target_commitish is required`) that hides the real cause: the
    // tag template rendered empty or `ctx.git_info` was not populated.
    if tag.is_empty() {
        anyhow::bail!(
            "gitea: release for {}/{} is missing required tag_name. Gitea \
             POST /repos/{{owner}}/{{repo}}/releases rejects empty `tag_name`. \
             Verify the release tag template renders to a non-empty value \
             (e.g. `{{{{ Tag }}}}` is unset during `--snapshot`) or set an \
             explicit `release.tag:` override.",
            owner,
            repo
        );
    }
    if commit.is_empty() {
        anyhow::bail!(
            "gitea: release for {}/{} (tag '{}') is missing required \
             target_commitish (commit SHA). Gitea creates the tag at this \
             SHA when it doesn't already exist; empty values are rejected. \
             This means the git stage did not populate `ctx.git_info.commit` \
             — re-run `task release` from inside the git working tree so \
             git porcelain can resolve HEAD, or supply the SHA via the \
             upstream pipeline.",
            owner,
            repo,
            tag
        );
    }

    let existing = find_release_by_tag(ctx, tag).await?;

    if let Some((release_id, existing_body)) = existing {
        // Release exists — update it with mode-based body composition.
        let final_body = compose_body_for_mode(release_mode, existing_body.as_deref(), body);

        let update_url = format!(
            "{}/api/v1/repos/{}/{}/releases/{}",
            api, enc_owner, enc_repo, release_id
        );
        let payload = serde_json::json!({
            "tag_name": tag,
            "target_commitish": commit,
            "name": name,
            "body": final_body,
            "draft": draft,
            "prerelease": prerelease,
        });

        retry_http_async_deadline(
            RetryLog::new("gitea: PATCH update release", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| client.patch(&update_url).json(&payload).send(),
            |status, body| {
                format!(
                    "gitea: update release failed (HTTP {status}): {}",
                    redact_bearer_tokens(body)
                )
            },
        )
        .await?;

        Ok(release_id)
    } else {
        // Release does not exist — create it.
        let create_url = format!("{}/api/v1/repos/{}/{}/releases", api, enc_owner, enc_repo);
        let payload = serde_json::json!({
            "tag_name": tag,
            "target_commitish": commit,
            "name": name,
            "body": body,
            "draft": draft,
            "prerelease": prerelease,
        });

        let resp = retry_http_async_deadline(
            RetryLog::new("gitea: POST create release", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| client.post(&create_url).json(&payload).send(),
            |status, body| {
                format!(
                    "gitea: create release failed (HTTP {status}): {}",
                    redact_bearer_tokens(body)
                )
            },
        )
        .await?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(anodizer_core::http::redacted)
            .context("gitea: parse create release response JSON")?;

        let release_id = json["id"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("gitea: create release response missing 'id' field"))?;

        Ok(release_id)
    }
}

/// Find an existing release by tag name.
///
/// Asks `GET /repos/{owner}/{repo}/releases/tags/{tag}` first. A 404 there
/// means either no release on a current server or no such route on one
/// older than Gitea 1.13, so it falls through to the paginated listing, which
/// answers both: every page is read until a short one, with no page cap.
/// A capped sweep read a repository holding more releases than the cap as
/// never released and created a second release for the tag.
///
/// Coordinates, retry policy and wall-clock budget all come from `ctx`; the
/// percent-encoded owner/repo path segments are derived here rather than
/// passed in, so there is one encoding site per call sequence.
///
/// Returns `Some((release_id, body))` if found, `None` otherwise.
pub(crate) async fn find_release_by_tag(
    ctx: &GiteaCtx<'_>,
    tag: &str,
) -> Result<Option<(u64, Option<String>)>> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let api = api_url.trim_end_matches('/');
    let enc_owner = encode_segment(owner);
    let enc_repo = encode_segment(repo);

    let by_tag_url = format!(
        "{}/api/v1/repos/{}/{}/releases/tags/{}",
        api,
        enc_owner,
        enc_repo,
        encode_segment(tag)
    );
    let by_tag = retry_http_async_deadline(
        RetryLog::new("gitea: GET release by tag", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(&by_tag_url).send(),
        |status, body| {
            format!(
                "gitea: get release by tag failed (HTTP {status}): {}",
                redact_bearer_tokens(body)
            )
        },
    )
    .await;
    match by_tag {
        Ok(resp) => {
            let release: serde_json::Value = resp
                .json()
                .await
                .map_err(anodizer_core::http::redacted)
                .context("gitea: parse release by tag JSON")?;
            return Ok(Some(release_id_and_body(&release)?));
        }
        Err(err) if anodizer_core::retry::http_status(&err) == 404 => {}
        Err(err) => return Err(err),
    }

    const PAGE_SIZE: u32 = 50;

    // A server or proxy that ignores `page` serves the same full page for
    // every number; the sweep ends on the first repeat rather than looping
    // for ever, and a repeat is an answer the caller cannot act on.
    let mut previous_key: Option<crate::forge::ListingPageKey> = None;
    // The range ends at `u32::MAX` so the overflow bail after the loop is
    // reachable in principle; no real listing has that many pages.
    for page in 1u32..=u32::MAX {
        if page > 1 && deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            bail!(
                "gitea: could not enumerate releases for tag '{tag}': the retry deadline \
                 passed while reading the listing (page {page})"
            );
        }
        let url = format!(
            "{}/api/v1/repos/{}/{}/releases?page={}&limit={}",
            api, enc_owner, enc_repo, page, PAGE_SIZE
        );

        let resp = retry_http_async_deadline(
            RetryLog::new(&format!("gitea: GET releases page {page}"), log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| client.get(&url).send(),
            |status, body| {
                format!(
                    "gitea: list releases failed (HTTP {status}): {}",
                    redact_bearer_tokens(body)
                )
            },
        )
        .await?;

        let page_text = resp
            .text()
            .await
            .map_err(anodizer_core::http::redacted)
            .context("gitea: read releases list page")?;
        let releases: Vec<serde_json::Value> =
            serde_json::from_str(&page_text).context("gitea: parse releases list JSON")?;

        if let Some(release) = releases
            .iter()
            .find(|release| release["tag_name"].as_str() == Some(tag))
        {
            return Ok(Some(release_id_and_body(release)?));
        }

        let key = crate::forge::ListingPageKey::of(&releases, page_text);
        if !releases.is_empty() && previous_key.as_ref() == Some(&key) {
            bail!(
                "gitea: could not enumerate releases for tag '{tag}': the listing served \
                 the same page twice (page {page} repeats page {}), so the server is not \
                 honoring the page parameter",
                page - 1
            );
        }
        previous_key = Some(key);

        // Fewer results than the page size means there are no more pages.
        if releases.len() < PAGE_SIZE as usize {
            return Ok(None);
        }
    }
    bail!("gitea: could not enumerate releases for tag '{tag}': the page counter overflowed")
}

fn release_id_and_body(release: &serde_json::Value) -> Result<(u64, Option<String>)> {
    let id = release["id"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("gitea: release missing 'id' field"))?;
    Ok((id, release["body"].as_str().map(str::to_string)))
}
