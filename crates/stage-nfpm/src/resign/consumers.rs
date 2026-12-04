//! Who takes the packages the package-sign stage signs, and what signing
//! them needs on the runner.

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::context::Context;
use anodizer_core::{EnvRequirement, PublisherKind};

/// The built-in publishers that upload a package file: every
/// [`PublisherKind`] that carries OS packages.
pub fn package_consumers() -> Vec<&'static str> {
    PublisherKind::all()
        .filter(|kind| kind.carries_os_packages())
        .map(PublisherKind::token)
        .collect()
}

/// True when no selected publisher takes a package file, so the stage has
/// nothing to sign for (a leg run with `--publishers npm,pypi,cargo`).
///
/// A package is taken by a publisher of [`package_consumers`], by the docker
/// stage when a crate has a `dockers_v2:` entry (a build context can hold a
/// package), and by a custom `publishers:` entry whose `artifact_types`
/// leave packages in. An empty `--publishers` list deselects nothing.
pub fn packages_fully_deselected(ctx: &Context) -> bool {
    if package_consumers()
        .iter()
        .any(|name| !ctx.publisher_deselected(name))
    {
        return false;
    }
    let docker_takes_packages = !ctx.publisher_deselected(PublisherKind::Docker.token())
        && ctx
            .config
            .crate_universe()
            .into_iter()
            .any(|c| c.dockers_v2.as_ref().is_some_and(|d| !d.is_empty()));
    if docker_takes_packages {
        return false;
    }
    let package_kinds = [
        ArtifactKind::LinuxPackage.as_str(),
        ArtifactKind::SourceRpm.as_str(),
    ];
    let custom_selected = ctx
        .config
        .publishers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .any(|(i, p)| {
            let takes_packages = p
                .artifact_types
                .as_ref()
                .is_none_or(|types| types.iter().any(|t| package_kinds.contains(&t.as_str())));
            let name = p.name.clone().unwrap_or_else(|| format!("publisher[{i}]"));
            takes_packages && !ctx.publisher_deselected(&name)
        });
    !custom_selected
}

/// The `--skip` word under which the run ships its packages unsigned.
pub(super) fn unsigned_skip_word(ctx: &Context) -> Option<&'static str> {
    ["sign", super::STAGE]
        .into_iter()
        .find(|word| ctx.should_skip(word))
}

/// What the stage needs on the runner, for `anodizer preflight`: the
/// variables and key files every configured package signature reads, `gpg`
/// when a deb, rpm or source rpm is signed, and `openssl` when an apk is.
/// Empty when the run ships its packages unsigned (`--skip=sign`,
/// `--skip=package-sign`) or uploads none.
pub fn publish_env_requirements(ctx: &Context) -> Vec<EnvRequirement> {
    if unsigned_skip_word(ctx).is_some() || packages_fully_deselected(ctx) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut gpg, mut openssl) = (false, false);
    for c in ctx.config.crate_universe() {
        for n in c.nfpms.iter().flatten() {
            for sig in [
                n.deb.as_ref().and_then(|f| f.signature.as_ref()),
                n.rpm.as_ref().and_then(|f| f.signature.as_ref()),
            ]
            .into_iter()
            .flatten()
            {
                gpg = true;
                crate::signature_env_requirements(sig, true, &mut out);
            }
            if let Some(sig) = n.apk.as_ref().and_then(|f| f.signature.as_ref()) {
                openssl = true;
                crate::signature_env_requirements(sig, false, &mut out);
            }
        }
    }
    if let Some(sig) = ctx.config.srpms.as_ref().and_then(|s| s.signature.as_ref()) {
        gpg = true;
        // The source rpm's `key_file` names a key in the runner's keyring,
        // so only the variables it reads are required.
        crate::signature_env_requirements(sig, false, &mut out);
    }
    for (wanted, name) in [(gpg, "gpg"), (openssl, "openssl")] {
        if wanted {
            out.push(EnvRequirement::Tool {
                name: name.to_string(),
            });
        }
    }
    out
}
