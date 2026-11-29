//! The write side of tag handling: creating, signing, deleting, and pushing
//! tags.
//!
//! Every entry point is idempotent by design — a release that failed after
//! tagging but before pushing must converge on re-run rather than bail, so
//! creating a tag that already points at `HEAD` reuses it (re-creating it
//! signed when an unsigned leftover would otherwise ship) and deleting an
//! already-absent tag succeeds. Reads that inform those decisions live in
//! [`super::position`].

use crate::run::RecordedCommand as _;
use anyhow::Result;
use std::path::Path;

use super::git_output_in;
use super::position::tag_points_at_head_in;

/// The `git tag` create flag selecting a signed (`-s`) versus unsigned (`-a`)
/// annotated tag. Pure so the flag choice is unit-testable without a real
/// signing key or a git repository.
pub(crate) fn tag_create_flag(sign: bool) -> &'static str {
    if sign { "-s" } else { "-a" }
}

/// Whether the annotated tag object named `tag` embeds a signature block.
///
/// Reads the raw object with `git cat-file tag <tag>` and looks for a GPG or
/// SSH signature armor header. Both signing formats are supported by the tag
/// create path (`gpg.format = ssh` vs the default openpgp), so both headers
/// count — distinguishing a signed tag from unsigned debris a prior run may
/// have left behind.
pub(crate) fn tag_is_signed(cwd: &Path, tag: &str) -> Result<bool> {
    let body = git_output_in(cwd, &["cat-file", "tag", tag])?;
    Ok(body.contains("-----BEGIN PGP SIGNATURE-----")
        || body.contains("-----BEGIN SSH SIGNATURE-----"))
}

/// Create an annotated tag in `cwd` and push it to `remote` (the release
/// remote, `git::release_remote_in`) when the repository has that remote.
#[allow(clippy::too_many_arguments)]
pub fn create_and_push_tag_in(
    cwd: &Path,
    remote: &str,
    tag: &str,
    message: &str,
    dry_run: bool,
    sign: bool,
    log: &crate::log::StageLogger,
    strict: bool,
) -> Result<()> {
    if dry_run {
        log.status(&format!(
            "(dry-run) would create {}tag {} (\"{}\")",
            if sign { "signed " } else { "" },
            tag,
            message
        ));
        return Ok(());
    }
    git_output_in(cwd, &["tag", tag_create_flag(sign), tag, "-m", message])?;

    if super::has_remote_in(cwd, remote) {
        super::RemoteTags::forget(cwd);
        git_output_in(cwd, &["push", remote, tag])?;
    } else if strict {
        anyhow::bail!("no '{remote}' remote found, cannot push tag (strict mode)");
    } else {
        log.warn(&format!("skipped push — no '{remote}' remote found"));
    }
    Ok(())
}

/// Create an annotated tag locally without pushing.
///
/// Writes `git tag -a <tag> -m <message>` in `cwd` (or `git tag -s …` when
/// `sign` is true, taking the signing key/method from the user's git config).
/// Does NOT push. The caller is responsible for pushing all tags (typically
/// atomically via [`push_branch_and_tags_atomic_in`]). `remote` is the
/// remote the run pushes to, which the refusal of a tag left at another
/// commit names in its push remedy.
pub fn create_tag_local_only(
    cwd: &Path,
    tag: &str,
    message: &str,
    remote: &str,
    dry_run: bool,
    sign: bool,
    log: &crate::log::StageLogger,
) -> Result<()> {
    if dry_run {
        log.status(&format!(
            "(dry-run) would create local {}tag {} (\"{}\")",
            if sign { "signed " } else { "" },
            tag,
            message
        ));
        return Ok(());
    }
    if let Err(e) = git_output_in(cwd, &["tag", tag_create_flag(sign), tag, "-m", message]) {
        // A prior `tag` run that committed writeback and created the tag but
        // failed to push leaves this exact debris behind; a re-run must be
        // idempotent when the leftover tag already points at the commit about
        // to be tagged, and actionable (not raw git noise) when it does not.
        let tag_ref = format!("refs/tags/{}", tag);
        if git_output_in(cwd, &["rev-parse", "--verify", "--quiet", &tag_ref]).is_ok() {
            if tag_points_at_head_in(cwd, tag)? {
                // A signed re-run over an UNSIGNED leftover must not silently
                // ship the unsigned tag. A local-only tag is a two-way door, so
                // delete and re-create it signed rather than reuse it.
                if sign && !tag_is_signed(cwd, tag)? {
                    delete_local_tag_in(cwd, tag)?;
                    git_output_in(cwd, &["tag", tag_create_flag(sign), tag, "-m", message])?;
                    log.status(&format!(
                        "tag {} existed unsigned at HEAD; re-created it signed",
                        tag
                    ));
                    return Ok(());
                }
                log.status(&format!(
                    "tag {} already exists and points at HEAD; reusing it",
                    tag
                ));
                return Ok(());
            }
            anyhow::bail!(
                "tag {} already exists in this clone at a commit other than HEAD; if it \
                 is a release, push it (git push {remote} {tag}); if it was withdrawn or left \
                 by a run that failed, delete it (git tag -d {tag}, or anodizer tag rollback) \
                 and re-run",
                tag
            );
        }
        return Err(e);
    }
    Ok(())
}

/// Delete a local tag (`git tag -d <tag>`). Returns `Ok(())` even when the
/// tag is missing so callers can run the delete idempotently.
///
/// `LC_ALL=C` is set on the spawn so the "tag not found" substring
/// match is locale-stable; a non-C locale would translate the message
/// and the idempotency check would silently degrade to bail-on-rerun.
pub fn delete_local_tag_in(cwd: &Path, tag: &str) -> Result<()> {
    let out = crate::git::git_command()
        .current_dir(cwd)
        .args(["tag", "-d", tag])
        .recorded_output()
        .map_err(|e| anyhow::anyhow!("failed to invoke git tag -d {tag}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // "tag not found" is fine — caller wanted it gone.
        if stderr.contains("not found") {
            return Ok(());
        }
        anyhow::bail!("git tag -d {tag} failed: {}", stderr.trim());
    }
    Ok(())
}

/// Whether this clone holds the commit `sha` names.
pub fn holds_commit_in(cwd: &Path, sha: &str) -> bool {
    git_output_in(cwd, &["cat-file", "-e", &format!("{sha}^{{commit}}")]).is_ok()
}

/// Fetch the one tag `tag` from `remote` into this clone, as the remote
/// holds it (an annotated tag stays annotated), and nothing else.
pub fn fetch_tag_in(cwd: &Path, remote: &str, tag: &str) -> Result<()> {
    let refspec = format!("refs/tags/{tag}:refs/tags/{tag}");
    crate::git::git_output_limited_in(
        cwd,
        &["fetch", "--no-tags", remote, &refspec],
        crate::git::GIT_REMOTE_READ_TIMEOUT,
        &[],
    )?;
    Ok(())
}

/// Delete a tag on `remote` (`git push <remote> :refs/tags/<tag>`), the
/// release remote `git::release_remote_in` names.
///
/// Idempotent: when the remote tag is already absent, git exits non-zero
/// with `"remote ref does not exist"` on stderr — that case is treated as
/// success so a rollback re-run after a partially-completed previous pass
/// doesn't print alarming WARN noise. Any other non-zero exit bubbles
/// up so callers (notably `tag rollback`) can warn-and-continue per tag
/// without aborting the whole pass.
///
/// `LC_ALL=C` is set on the spawn so the substring match is
/// locale-stable.
pub fn delete_remote_tag_in(cwd: &Path, remote: &str, tag: &str) -> Result<()> {
    let refspec = format!(":refs/tags/{}", tag);
    super::RemoteTags::forget(cwd);
    let out = crate::git::git_capture_in(cwd, &["push", remote, &refspec])
        .map_err(|e| anyhow::anyhow!("failed to invoke git push {remote} {refspec}: {e:#}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Already-absent on the remote → treat as success. Covers both
        // `"remote ref does not exist"` (modern git) and the older
        // `"unable to delete '<refspec>': remote ref does not exist"`
        // wording — substring match catches both.
        if stderr.contains("remote ref does not exist") {
            tracing::warn!(
                "remote tag {tag} already absent on {remote} — treating as deleted (idempotent)"
            );
            return Ok(());
        }
        let raw = format!("git push {remote} {} failed: {}", refspec, stderr.trim());
        anyhow::bail!("{}", crate::redact::redact_process_env(&raw));
    }
    Ok(())
}

/// Inputs to [`push_branch_and_tags_atomic_in`].
///
/// Groups the push target (`remote` + optional `branch`), the `tags` to push,
/// and the `dry_run` / `strict` toggles so the public helper reads cleanly at
/// call sites instead of carrying a long positional argument list.
///
/// Ref combinations the helper accepts:
/// - `branch = Some` + non-empty `tags` → `git push --atomic <remote> HEAD:refs/heads/<branch> <tags…>`
/// - `branch = Some` + empty `tags` → `git push <remote> HEAD:refs/heads/<branch>`
/// - `branch = None` + non-empty `tags` → `git push --atomic <remote> <tags…>`
/// - `branch = None` + empty `tags` → no-op (logs a warning)
#[derive(Debug, Clone)]
pub struct AtomicPushSpec<'a> {
    /// Remote name to push to (e.g. `"origin"`).
    pub remote: &'a str,
    /// Branch to push HEAD to as `refs/heads/<branch>`, or `None` to push tags only.
    pub branch: Option<&'a str>,
    /// Tags to push.
    pub tags: &'a [String],
    /// When true, log the would-run push instead of executing it.
    pub dry_run: bool,
    /// When true, a missing remote is an error rather than a skipped no-op.
    pub strict: bool,
}

/// Push an optional `branch` and all `tags` to a `remote` atomically.
///
/// See [`AtomicPushSpec`] for the accepted ref combinations.
///
/// When `spec.dry_run` is true, logs what would happen without executing. When
/// the remote does not exist and `spec.strict` is true, returns an error;
/// otherwise logs a warning and returns `Ok(())`.
///
/// HEAD is pushed to `refs/heads/<branch>` (rather than `<branch>` alone) so
/// detached-HEAD checkouts (notably `actions/checkout@v4` with `ref: <sha>`)
/// work without a local branch ref.
///
/// A non-fast-forward rejection — the most likely failure when pushing a
/// version-sync bump commit — is rewrapped with an actionable message before
/// the raw (redacted) git output.
pub fn push_branch_and_tags_atomic_in(
    cwd: &Path,
    spec: &AtomicPushSpec<'_>,
    log: &crate::log::StageLogger,
) -> Result<()> {
    let AtomicPushSpec {
        remote,
        branch,
        tags,
        dry_run,
        strict,
    } = *spec;

    if dry_run {
        let tag_list = tags.join(", ");
        match branch {
            Some(b) => log.status(&format!(
                "(dry-run) would push branch '{}' + tags [{}] to '{}' atomically",
                b, tag_list, remote
            )),
            None => log.status(&format!(
                "(dry-run) would push tags [{}] to '{}' atomically",
                tag_list, remote
            )),
        }
        return Ok(());
    }

    if branch.is_none() && tags.is_empty() {
        log.warn("nothing to push (no branch, no tags)");
        return Ok(());
    }

    if !super::has_remote_in(cwd, remote) {
        if strict {
            anyhow::bail!("no '{remote}' remote found, cannot push (strict mode)");
        }
        log.warn(&format!("skipped push — no '{remote}' remote found"));
        return Ok(());
    }

    super::RemoteTags::forget(cwd);

    // Nothing to push atomically when the tags list is empty — fall back to a
    // plain branch push. --atomic with a single ref is valid git syntax but
    // misleading in log output and unnecessary for atomicity guarantees.
    if tags.is_empty() {
        let Some(b) = branch else {
            // branch=None + tags empty is rejected by the guard above.
            unreachable!("branch is Some whenever tags is empty (guarded above)")
        };
        log.verbose(&format!(
            "no tags to push; pushing branch '{}' to '{}' without --atomic",
            b, remote
        ));
        let head_refspec = format!("HEAD:refs/heads/{}", b);
        return push_with_ff_hint(cwd, &["push", remote, &head_refspec], remote, branch);
    }

    let head_refspec = branch.map(|b| format!("HEAD:refs/heads/{}", b));
    let mut args: Vec<&str> = vec!["push", "--atomic", remote];
    if let Some(ref rs) = head_refspec {
        args.push(rs.as_str());
    }
    for tag in tags {
        args.push(tag.as_str());
    }
    push_with_ff_hint(cwd, &args, remote, branch)
}

/// Run a `git push …` invocation and, on a non-fast-forward rejection, prepend
/// an actionable hint before the raw (already-redacted) git error.
///
/// `branch` names the release branch in the hint when known; falls back to a
/// generic ref message when pushing tags only.
fn push_with_ff_hint(cwd: &Path, args: &[&str], remote: &str, branch: Option<&str>) -> Result<()> {
    match git_output_in(cwd, args) {
        Ok(_) => Ok(()),
        Err(e) => {
            let raw = format!("{e:#}");
            // `! [rejected]` / `non-fast-forward` are git's stable English
            // markers for a stale-ref rejection (`LC_ALL=C` is set on the
            // spawn, so the wording does not localize).
            if raw.contains("[rejected]") || raw.contains("non-fast-forward") {
                let target = match branch {
                    Some(b) => format!("{remote}/{b}"),
                    None => format!("a tag ref on '{remote}'"),
                };
                anyhow::bail!(
                    "push rejected (non-fast-forward): {target} moved since checkout. \
                     Pull/rebase the release branch and re-run, or drop --push to push \
                     the tag only.\n{raw}"
                );
            }
            Err(e)
        }
    }
}
