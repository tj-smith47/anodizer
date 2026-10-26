//! The warning the rollback dispatch and the preflight print when a
//! publisher's rollback credential does not reach the run
//! ([`anodizer_core::Publisher::missing_rollback_scope`]), and the two
//! gates a publisher answers that question with from the credentials its own
//! rollback resolves.

use anodizer_core::Publisher;

/// The label of `publisher` when one of `credentials` does not resolve, for
/// the preflight question over every active entry: each entry's rollback
/// reads its own credential, so one entry without one leaves that entry's
/// work in place. `None` when the publisher keeps its work on rollback, names
/// no scope, or has no entry. A credential that does not render (`Err`)
/// counts as missing, since the rollback fails on it the same way.
pub(crate) fn missing_unless_every_resolves<P: Publisher + ?Sized>(
    publisher: &P,
    credentials: impl IntoIterator<Item = anyhow::Result<Option<String>>>,
) -> Option<&'static str> {
    if publisher.retain_on_rollback() {
        return None;
    }
    let label = publisher.rollback_scope_needed()?;
    credentials
        .into_iter()
        .any(|c| !matches!(c, Ok(Some(_))))
        .then_some(label)
}

/// The label of `publisher` when none of `credentials` resolves, for the
/// rollback of recorded work: a target with a credential is still unwound,
/// and the rollback itself reports each target it could not reach. `None`
/// when the publisher keeps its work on rollback, names no scope, or the
/// record holds no target.
pub(crate) fn missing_unless_any_resolves<P: Publisher + ?Sized>(
    publisher: &P,
    credentials: impl IntoIterator<Item = anyhow::Result<Option<String>>>,
) -> Option<&'static str> {
    if publisher.retain_on_rollback() {
        return None;
    }
    let label = publisher.rollback_scope_needed()?;
    let mut any = false;
    for c in credentials {
        if matches!(c, Ok(Some(_))) {
            return None;
        }
        any = true;
    }
    any.then_some(label)
}

/// Format a uniform "credential unavailable" warn line for the two
/// call sites that consume [`anodizer_core::Publisher::missing_rollback_scope`]
/// (`rollback::run_with_publishers`,
/// `preflight::run_publisher_preflight_extension`), so their messages
/// stay byte-identical.
///
/// `prefix` identifies the calling subsystem (`"rollback"`,
/// `"preflight"`); `publisher` and `label` are the publisher name and
/// the raw scope label string.
pub(crate) fn warn_scope_unavailable_msg(prefix: &str, publisher: &str, label: &str) -> String {
    format!(
        "'{publisher}' skipped during {prefix} — rollback credential '{label}' unavailable \
         (set the variable the label names, or the token or key the publish read from the \
         config, a token file or a login)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::context::Context;
    use anodizer_core::{
        EnvSource, LayeredEnvSource, MapEnvSource, rollback_scope_label_available,
    };
    use std::sync::Arc;

    #[test]
    fn an_issued_token_overlaid_on_the_env_is_available() {
        // Base has NO ambient CARGO_REGISTRY_TOKEN (the OIDC case); the issued
        // token is overlaid on top. The rollback gate must see it as available.
        let mut ctx = Context::test_fixture();
        let base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new());
        ctx.set_env_source(LayeredEnvSource::new(
            base,
            [("CARGO_REGISTRY_TOKEN", "cio-minted-xyz")],
        ));
        assert!(rollback_scope_label_available(
            "CARGO_REGISTRY_TOKEN yank",
            &ctx
        ));

        let bare_base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new());
        ctx.set_env_source(LayeredEnvSource::new(bare_base, [("SOMETHING_ELSE", "v")]));
        assert!(!rollback_scope_label_available(
            "CARGO_REGISTRY_TOKEN yank",
            &ctx
        ));
    }

    #[test]
    fn the_github_alias_applies_only_to_the_github_label() {
        let mut ctx = Context::test_fixture();
        ctx.set_env_source(MapEnvSource::new().with("ANODIZER_OTHER_TOKEN", "yyy"));
        assert!(!rollback_scope_label_available("OTHER_TOKEN write", &ctx));
    }

    #[test]
    fn warn_msg_includes_prefix_publisher_label_and_remedy() {
        let msg = warn_scope_unavailable_msg("rollback", "homebrew", "GITHUB_TOKEN contents:write");
        assert_eq!(
            msg,
            "'homebrew' skipped during rollback — rollback credential 'GITHUB_TOKEN \
             contents:write' unavailable (set the variable the label names, or the token or \
             key the publish read from the config, a token file or a login)"
        );
    }

    #[test]
    fn warn_msg_uses_supplied_prefix_verbatim() {
        let r = warn_scope_unavailable_msg("tag-rollback", "p", "X");
        assert!(r.contains("during tag-rollback —"), "got {r}");
        let p = warn_scope_unavailable_msg("preflight", "p", "X");
        assert!(p.contains("during preflight —"), "got {p}");
    }
}
