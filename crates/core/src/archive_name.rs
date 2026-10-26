//! Single source of truth for archive asset naming.
//!
//! The archive stage names every release asset by rendering a `name_template`
//! against a set of per-target template variables (`Os`, `Arch`, `Target`, plus
//! the micro-architecture variants `Arm` / `Arm64` / `Amd64` / `Mips` / `I386`)
//! and appending the archive format as the file extension. Several other
//! features must compute the *same* filename without producing an archive on
//! disk — most notably cargo-binstall metadata derivation, which has to emit a
//! `pkg_url` pointing at an asset whose name exactly matches what the archive
//! stage will later upload.
//!
//! Centralising the default templates, the per-target variant seeding, and the
//! format→extension / format→`pkg_fmt` mappings here guarantees those derived
//! names cannot drift from the archive stage's own output: a `pkg_url` derived
//! through [`render_archive_asset_name_with_variant`] resolves to byte-identical bytes as the
//! archive the release uploads, eliminating the "binstall 404" class by
//! construction.

use anyhow::{Context as _, Result};

use crate::context::Context;
use crate::target::map_target;

/// The micro-architecture variant suffix as a literal, so a default template
/// that ends in it can be built with `concat!` instead of re-typing the clause.
///
/// `concat!` takes literals only, which is why this is a macro rather than a
/// second `const`; [`MICRO_ARCH_VARIANT_SUFFIX`] is the value every non-literal
/// consumer should read.
macro_rules! micro_arch_variant_suffix {
    () => {
        "{% if Arm %}v{{ Arm }}{% endif %}{% if Mips %}_{{ Mips }}{% endif %}{% if Amd64 and Amd64 != \"v1\" %}{{ Amd64 }}{% endif %}"
    };
}

/// Canonical archive name template used when a crate sets no
/// `archive.name_template:`. The default
/// (`{{ .ProjectName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}…`) with the
/// micro-architecture variant suffixes appended.
pub const DEFAULT_NAME_TEMPLATE: &str = concat!(
    "{{ .ProjectName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}",
    micro_arch_variant_suffix!()
);

/// Multi-crate variant of [`DEFAULT_NAME_TEMPLATE`]. Identical in shape; the
/// archive stage rebinds `ProjectName` to the per-crate name so each crate's
/// stem is distinct without forcing users to hand-author `archive.name_template:`.
pub const DEFAULT_NAME_TEMPLATE_MULTI_CRATE: &str = DEFAULT_NAME_TEMPLATE;

/// Default name template for `format: binary` archives (uses `{{ .Binary }}`
/// rather than `{{ .ProjectName }}` so each binary is named individually).
pub const DEFAULT_BINARY_NAME_TEMPLATE: &str = concat!(
    "{{ .Binary }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}",
    micro_arch_variant_suffix!()
);

/// The full micro-architecture variant suffix — the `Arm` / `Mips` / `Amd64`
/// tail shared by the Linux-capable asset namers: the archive stage's
/// [`DEFAULT_NAME_TEMPLATE`] / [`DEFAULT_BINARY_NAME_TEMPLATE`] and the
/// `makeself` `.run` default.
///
/// Those namers can target Linux/embedded triples, so all three dimensions can
/// occur: 32-bit ARM (`armv7`/`armv6`, carried in `Arm`), MIPS variants
/// (carried in `Mips`), and the x86-64 micro-architecture level (`Amd64`).
/// Centralising the clause keeps the *suffix* byte-identical across every
/// default that appends it — only the suffix is shared, not the whole template:
/// the archive defaults prefix it with the dotted `{{ .ProjectName }}…` stem
/// while the makeself default uses the bare `{{ ProjectName }}…` form, so the
/// prefixes differ by design. Each consumer carries a drift test holding its own
/// default to this const so the shared tail cannot drift between them.
pub const MICRO_ARCH_VARIANT_SUFFIX: &str = micro_arch_variant_suffix!();

/// The baseline x86-64 microarchitecture level.
///
/// An ordinary amd64 build carries this level, and every default template
/// guards against emitting it (`Amd64 != "v1"`) so the common single-variant
/// build keeps its historical, suffix-free name. Only the optimized levels
/// (`v2`/`v3`/`v4`) reach an asset name or a package's architecture field.
pub const AMD64_BASELINE_VARIANT: &str = "v1";

/// The amd64-only subset of [`MICRO_ARCH_VARIANT_SUFFIX`] — the suffix the
/// macOS/Windows OS-installer family (`app_bundles`, `dmgs`, `pkgs`, `msis`,
/// `nsis`) default name templates append.
///
/// That amd64 is the lone micro-architecture dimension this family
/// disambiguates is structural to Rust, not arbitrary special-casing: 32-bit
/// ARM and MIPS variants are encoded in the **target triple** (`armv7-…` vs
/// `armv6-…`, `mips-…` vs `mipsel-…`), so they already render a distinct
/// `Arch`; only the x86-64 micro-architecture levels share one triple
/// (`x86_64-…`, differing solely by `-Ctarget-cpu=x86-64-v{2,3}`) and therefore
/// one `Arch`. The build stage consequently only detects `amd64_variant`
/// (stored in `Artifact.metadata["amd64_variant"]`), and these OSes have no
/// 32-bit-ARM/MIPS targets at all — so amd64 is the only clause this family
/// needs. Appending it lets two amd64 builds of the same target (a baseline
/// `v1` and a `v3` tuned with `-Ctarget-cpu=x86-64-v3`) render distinct
/// installer names instead of one silently clobbering the other; `v1` (the
/// baseline) renders no suffix so the common single-variant build keeps its
/// historical name.
pub const INSTALLER_AMD64_VARIANT_SUFFIX: &str =
    "{% if Amd64 and Amd64 != \"v1\" %}{{ Amd64 }}{% endif %}";

/// Seed the per-target template variables a `name_template` reads.
///
/// Sets `Os`, `Arch`, and `Target` from [`map_target`] (`Abi` follows
/// `Target`, see [`crate::target::abi_from_target`]), plus the
/// micro-architecture variant vars (`Arm`, `Arm64`, `Amd64`, `Mips`, `I386`),
/// all reset every call so a prior target's value can never leak.
///
/// The default `name_template` concatenates `{{ .Arch }}{% if Arm %}v{{ Arm }}…`,
/// so the ARM micro-architecture must be carried in `Arm` with `Arch` reduced to
/// the bare `"arm"` — otherwise `{{ .Arch }}v{{ .Arm }}` would double to
/// `armv7v7`. This mirrors the project's tested invariant in
/// `stage-snapcraft::compute_snap_filename`
/// (`tests::test_armv7_target_splits_arch_and_arm_for_default_template`:
/// `linux_armv7`, not `linux_armv7v7`).
///
/// For every other architecture the default template's `{% if Arm %}` /
/// `{% if Mips %}` guards must emit NOTHING (the go-arch `Arch` token alone is
/// the asset suffix), so `Arm64` / `Mips` / `I386` are left empty. `Amd64` is
/// the exception: an x86-64 target seeds the `"v1"` baseline — the value every
/// seeding policy gives an untagged x86-64 binary — so `{{ Amd64 }}` renders
/// identically in an archive name and in a build/installer name for the same
/// binary. The default templates guard the clause with `Amd64 != "v1"`, so the
/// rendered asset names stay byte-identical to what the archive stage has
/// always produced — the contract every consumer of a derived name
/// (binstall, nix, …) depends on.
pub fn seed_target_vars(ctx: &mut Context, target: &str) {
    seed_target_vars_in(ctx.template_vars_mut(), target);
}

/// [`seed_target_vars`] against the variable map directly, for a caller that
/// renders a name off a CLONED variable set rather than the live context —
/// the sign stage derives a binary signature's asset name without disturbing
/// the vars the run's other templates render under.
pub fn seed_target_vars_in(vars: &mut crate::template::TemplateVars, target: &str) {
    let (os, arch) = map_target(target);
    vars.set("Os", &os);
    vars.set("Target", target);

    reset_variant_vars(vars);

    // ARM is the only architecture whose default-template suffix lives in a
    // variant var: split `armv7`/`armv6` into `Arch="arm"` + `Arm="7"/"6"` so
    // `{{ .Arch }}v{{ .Arm }}` renders `armv7` rather than `armv7v7`. Every
    // other go-arch is carried whole in `Arch` with no variant suffix.
    if let Some(version) = arch.strip_prefix("armv") {
        vars.set("Arch", "arm");
        vars.set("Arm", version);
    } else {
        if arch == "amd64" {
            vars.set("Amd64", AMD64_BASELINE_VARIANT);
        }
        vars.set("Arch", &arch);
    }
}

/// Reset every micro-architecture variant template var (`Arm`, `Arm64`,
/// `Amd64`, `Mips`, `I386`, `Ppc64`, `Riscv64`) to the empty string.
///
/// The single reset behind [`seed_target_vars`] and [`seed_variant_vars`],
/// also called directly by stages whose host-build (no-triple) paths must
/// clear the variant vars a previous target seeded — resetting a subset is
/// how a stale `Arm64="v8"` leaks into the next render.
pub fn reset_variant_vars(vars: &mut crate::template::TemplateVars) {
    vars.set("Arm", "");
    vars.set("Arm64", "");
    vars.set("Amd64", "");
    vars.set("Mips", "");
    vars.set("I386", "");
    vars.set("Ppc64", "");
    vars.set("Riscv64", "");
}

/// The `Ppc64` level every 64-bit PowerPC build is seeded with: the toolchain
/// baseline, so `targetVariant` renders nothing for it.
pub const PPC64_BASELINE_VARIANT: &str = "power8";

/// The `Riscv64` profile every 64-bit RISC-V build is seeded with: the
/// toolchain baseline, so `targetVariant` renders nothing for it.
pub const RISCV64_BASELINE_VARIANT: &str = "rva20u64";

/// Seed the micro-architecture variant template vars (`Arm`, `Arm64`, `Amd64`,
/// `Mips`, `I386`, `Ppc64`, `Riscv64`) from a target triple's first component
/// — the build/installer naming policy, distinct from [`seed_target_vars`]'s
/// archive-asset policy.
///
/// Where [`seed_target_vars`] arm-splits `Arch` for archive-asset names, this
/// policy never touches `Arch`; it seeds each family's default
/// micro-architecture level so a user template referencing `{{ .Amd64 }}` /
/// `{{ .Arm64 }}` / `{{ .I386 }}` renders the same value in a build binary
/// name and in a makeself/AppImage filename for the same binary:
/// `aarch64` → `Arm64="v8"`, `x86_64` → `Amd64=<variant>` (the binary's
/// `amd64_variant` metadata, defaulting to the `"v1"` baseline when untagged),
/// `i686` → `I386="sse2"`, `powerpc64` / `powerpc64le` →
/// `Ppc64="power8"`, `riscv64gc` → `Riscv64="rva20u64"`.
///
/// `Arm` and `Mips` are NEVER seeded: every consumer of this policy carries
/// the whole `map_target` arch token (`armv7`, `mips64el`, …) in `Arch`, so a
/// non-empty `Arm`/`Mips` doubles every default filename that appends
/// [`MICRO_ARCH_VARIANT_SUFFIX`]'s `{% if Arm %}v{{ Arm }}` /
/// `{% if Mips %}_{{ Mips }}` clauses (`…_armv7v7.run`,
/// `…_mips64el_mips64el`) — the same contract [`seed_target_vars`] holds for
/// archive names, where the composite token instead splits into
/// `Arch="arm"` + `Arm="7"`.
///
/// All seven vars are reset every call so a prior target's value cannot leak.
pub fn seed_variant_vars(
    vars: &mut crate::template::TemplateVars,
    target: &str,
    amd64_variant: Option<&str>,
) {
    reset_variant_vars(vars);
    match target.split('-').next().unwrap_or("") {
        "aarch64" => vars.set("Arm64", "v8"),
        "x86_64" => vars.set("Amd64", amd64_variant.unwrap_or(AMD64_BASELINE_VARIANT)),
        "i686" | "i386" | "i586" => vars.set("I386", "sse2"),
        "powerpc64" | "powerpc64le" | "ppc64" | "ppc64le" => {
            vars.set("Ppc64", PPC64_BASELINE_VARIANT);
        }
        "riscv64" | "riscv64gc" => vars.set("Riscv64", RISCV64_BASELINE_VARIANT),
        _ => {}
    }
}

/// Seed the whole per-target scope of one built artifact under the
/// build/installer naming policy: `Os`, the composite `Arch` token
/// ([`map_target`]), `Target` (`Abi` follows it) and every variant var
/// ([`seed_variant_vars`]).
///
/// The one spelling for a scope that renders a template per artifact — a
/// signature name, an SBOM document, an upload URL, a publisher command — so
/// `{{ targetVariant . }}` reads the same `v3_gnu` in each of them for the
/// same binary. `amd64_variant` is the artifact's `amd64_variant` metadata.
///
/// An artifact with no target (a checksum file, a source archive, an SBOM of
/// the whole release) clears the whole scope instead
/// ([`crate::template::clear_per_target_vars`]): the variables are shared
/// with every stage that ran before, so a scope that only skipped the seeding
/// rendered the previous artifact's `Target` and `Abi` into this one's name.
pub fn seed_artifact_target_vars(
    vars: &mut crate::template::TemplateVars,
    target: Option<&str>,
    amd64_variant: Option<&str>,
) {
    let Some(target) = target else {
        crate::template::clear_per_target_vars(vars);
        return;
    };
    let (os, arch) = map_target(target);
    vars.set("Os", &os);
    vars.set("Arch", &arch);
    vars.set("Target", target);
    seed_variant_vars(vars, target, amd64_variant);
}

/// Seed the `Amd64` micro-architecture variant template var from a built
/// binary's `amd64_variant` metadata.
///
/// Installer stages call this per `(target, variant)` so a `name` template —
/// the stage default (which appends [`INSTALLER_AMD64_VARIANT_SUFFIX`]) or a
/// user override referencing `{{ Amd64 }}` — can disambiguate two amd64 builds
/// of the same target.
///
/// `arch` is the binary's [`map_target`]-mapped arch token: an amd64 binary
/// with no `amd64_variant` metadata seeds the `"v1"` baseline — the same
/// value [`seed_variant_vars`] and [`seed_target_vars`] give an untagged
/// x86-64 binary, so `{{ Amd64 }}` renders one value everywhere for the same
/// binary — while a non-amd64 binary seeds the empty string (the level is an
/// x86-64 dimension; every policy leaves it empty for other arches). The
/// default templates' `Amd64 != "v1"` guard keeps the baseline suffix-free,
/// preserving the single-variant historical name.
///
/// Takes the [`TemplateVars`](crate::template::TemplateVars) directly rather
/// than a [`Context`] so both the ctx-render installer stages
/// (appbundle/pkg/msi/dmg, which pass `ctx.template_vars_mut()`) and the
/// clone-render stage (nsis, which renders against a cloned `name_vars`) share
/// one helper.
pub fn seed_amd64_variant_var(
    vars: &mut crate::template::TemplateVars,
    arch: &str,
    amd64_variant: Option<&str>,
) {
    let value = match amd64_variant {
        Some(v) => v,
        None if arch == "amd64" => AMD64_BASELINE_VARIANT,
        None => "",
    };
    vars.set("Amd64", value);
}

/// Seed the COMPLETE per-target naming scope an archive `name_template`
/// renders under: the target vars ([`seed_target_vars_in`]), the group's
/// amd64 micro-architecture level overlaid on top, `CrateName`, and the
/// `Binary` the entry names its output after.
///
/// The one spelling of that scope. The archive stage seeds it before
/// rendering each entry's name, and the sign stage seeds the same scope on a
/// cloned variable set to derive a binary signature's asset name — a second
/// spelling on either side is a signature named after an archive the release
/// never uploads.
pub fn seed_archive_name_vars(
    vars: &mut crate::template::TemplateVars,
    target: &str,
    crate_name: &str,
    binary: &str,
    amd64_variant: Option<&str>,
) {
    seed_target_vars_in(vars, target);
    let (_, arch) = map_target(target);
    seed_amd64_variant_var(vars, &arch, amd64_variant);
    vars.set("CrateName", crate_name);
    vars.set("Binary", binary);
}

/// The default `name_template` the archive stage applies to a crate that sets
/// none: the multi-crate default when this run archives more than one crate,
/// the single-crate default otherwise.
pub fn default_archive_name_template(ctx: &Context) -> String {
    if archives_more_than_one_crate(ctx) {
        DEFAULT_NAME_TEMPLATE_MULTI_CRATE.to_string()
    } else {
        DEFAULT_NAME_TEMPLATE.to_string()
    }
}

/// Whether more than one crate of the run's universe is archived, which
/// decides both the default `name_template` and whether `ProjectName` is
/// rebound to the per-crate name while a name is rendered
/// ([`crate::config::Config::several_crates_produce`]: the `--crate`
/// selection is not read).
pub fn archives_more_than_one_crate(ctx: &Context) -> bool {
    ctx.config
        .several_crates_produce(|c| crate::archive_selection::produces_archives(c, &ctx.artifacts))
}

/// The `ProjectName` an archive of `crate_name` is named under, the one
/// answer every renderer of an archive name reads (the archive stage, a
/// binary signature's name, the binstall `pkg_url`, the `curl | sh`
/// installer): the crate's name when several crates archive (`multi_crate`,
/// from [`archives_more_than_one_crate`] or
/// [`config_archives_more_than_one_crate`]) or when the crates tag
/// separately, since each crate's own scope binds it there; the project's
/// name otherwise (the root `ProjectName`: a caller inside a crate's scope
/// has that variable bound to the crate).
pub fn archive_project_name(ctx: &Context, crate_name: &str, multi_crate: bool) -> String {
    if multi_crate || crate::crate_scope::crates_tagged_separately(ctx) {
        crate_name.to_string()
    } else {
        ctx.config.project_name.clone()
    }
}

/// [`archives_more_than_one_crate`] answered from CONFIG alone.
///
/// The registry-aware answer counts a crate that configures archives but no
/// builds only once something archivable is registered for it, so `anodizer
/// build` (an empty registry) and `anodizer release --publish-only` (a registry
/// rehydrated from the preserved manifest) disagree about it. A derivation that
/// must name one asset identically under both commands asks this instead.
pub fn config_archives_more_than_one_crate(ctx: &Context) -> bool {
    let empty = crate::artifact::ArtifactRegistry::new();
    ctx.config
        .several_crates_produce(|c| crate::archive_selection::produces_archives(c, &empty))
}

/// The project-wide default archive format (`defaults.archives.formats[0]`,
/// falling back to `tar.gz`). Used when an archive entry sets no `formats:`.
pub fn global_default_archive_format(ctx: &Context) -> String {
    ctx.config
        .defaults
        .as_ref()
        .and_then(|d| d.archives.as_ref())
        .and_then(|a| a.formats.as_ref())
        .and_then(|f| f.first())
        .cloned()
        .unwrap_or_else(|| "tar.gz".to_string())
}

/// The project-wide `defaults.archives.format_overrides`, the list an entry
/// that sets none of its own inherits.
pub fn global_format_overrides(ctx: &Context) -> Vec<crate::config::FormatOverride> {
    ctx.config
        .defaults
        .as_ref()
        .and_then(|d| d.archives.as_ref())
        .and_then(|a| a.format_overrides.clone())
        .unwrap_or_default()
}

/// Every format one archive entry produces for `target`, in the order the
/// archive stage writes them: the first `format_overrides[]` entry whose `os:`
/// prefixes the target's OS wins, else the entry's own `formats[]`, else
/// `global_default`.
///
/// An entry's own `format_overrides:` REPLACE the global list rather than
/// extending it, and an override carrying an empty (or absent) `formats:` is a
/// typo the archive stage falls through on rather than honoring — an empty `os:`
/// likewise, since an empty prefix matches every target.
///
/// THE resolver: the archive stage plans its outputs through this, and every
/// derivation that must name the asset the stage will write (binstall's
/// `pkg_url`, a raw binary's signature) reads the same answer.
pub fn archive_formats_for_target(
    archive: &crate::config::ArchiveConfig,
    target: &str,
    global_overrides: &[crate::config::FormatOverride],
    global_default: &str,
) -> Vec<String> {
    let (os, _arch) = map_target(target);
    let overrides: &[crate::config::FormatOverride] = archive
        .format_overrides
        .as_deref()
        .unwrap_or(global_overrides);
    overrides
        .iter()
        .find(|ov| !ov.os.is_empty() && os.starts_with(&ov.os))
        .and_then(|ov| ov.formats.as_ref().filter(|f| !f.is_empty()).cloned())
        .or_else(|| archive.formats.as_ref().filter(|f| !f.is_empty()).cloned())
        .unwrap_or_else(|| vec![global_default.to_string()])
}

/// The first format [`archive_formats_for_target`] resolves — the one an
/// entry's primary output carries.
pub fn archive_format_for_target(
    archive: &crate::config::ArchiveConfig,
    target: &str,
    global_overrides: &[crate::config::FormatOverride],
    global_default: &str,
) -> String {
    archive_formats_for_target(archive, target, global_overrides, global_default)
        .into_iter()
        .next()
        .unwrap_or_else(|| global_default.to_string())
}

/// Render an archive's *stem* (filename without the format extension) for a
/// single target by seeding the per-target vars and rendering `name_template`.
///
/// The caller is responsible for any non-target template vars the template
/// reads (`ProjectName`, `Version`, `CrateName`, `Binary`); this only owns the
/// per-target dimension. Returns the rendered stem.
pub fn render_archive_stem(ctx: &mut Context, name_template: &str, target: &str) -> Result<String> {
    seed_target_vars(ctx, target);
    ctx.render_template(name_template)
        .with_context(|| format!("render archive name template for target '{target}'"))
}

/// Render a complete archive *asset filename* (stem + format extension) for a
/// single target, with the group's amd64 micro-architecture level overlaid — the exact seeding sequence the archive stage performs
/// ([`seed_target_vars`] then [`seed_amd64_variant_var`] with the group's
/// `amd64_variant` metadata), so a derived name for a v2/v3-tuned target
/// carries the same `amd64v3`-style suffix the uploaded archive does.
///
/// Config-time callers obtain `amd64_variant` from
/// [`crate::build_env::config_time_amd64_variant`]; `None` renders the
/// baseline.
///
/// `format` is the archive format string as configured (`tar.gz`, `zip`,
/// `tar.xz`, …); it becomes the file extension exactly as the archive stage
/// writes it (`{stem}.{format}`), e.g. `anodizer-1.2.3-linux-amd64.tar.gz`.
pub fn render_archive_asset_name_with_variant(
    ctx: &mut Context,
    name_template: &str,
    target: &str,
    format: &str,
    amd64_variant: Option<&str>,
) -> Result<String> {
    let stem = if amd64_variant.is_some() {
        seed_target_vars(ctx, target);
        let (_, arch) = map_target(target);
        seed_amd64_variant_var(ctx.template_vars_mut(), &arch, amd64_variant);
        ctx.render_template(name_template)
            .with_context(|| format!("render archive name template for target '{target}'"))?
    } else {
        render_archive_stem(ctx, name_template, target)?
    };
    // `format: binary` publishes the executable itself, so the archive stage
    // writes the rendered stem (plus the Windows `.exe` suffix) with no format
    // extension. Appending `.binary` here would derive an asset name no
    // release ever uploads — the 404 class this module exists to prevent.
    if format == crate::artifact::FORMAT_BINARY {
        return Ok(binary_output_name(stem, target));
    }
    Ok(format!("{stem}.{format}"))
}

/// The file name a `format: binary` archive entry writes for `stem` on
/// `target`: the stem itself, carrying `.exe` on a Windows target unless it
/// already ends in one.
///
/// THE spelling of that rule. The archive stage names the file it produces with
/// it and this module derives the asset name consumers (binstall, the installer
/// script) download with it, so a second spelling on either side is a download
/// URL pointing at a name no release carries.
pub fn binary_output_name(stem: String, target: &str) -> String {
    if crate::target::is_windows(target) && !stem.ends_with(".exe") {
        format!("{stem}.exe")
    } else {
        stem
    }
}

/// Map an archive `format` string to cargo-binstall's `pkg_fmt` value.
///
/// cargo-binstall enumerates a fixed set of package formats; the archive
/// `format` strings anodizer produces map onto them as follows. `None` is
/// returned for formats cargo-binstall cannot binstall (e.g. `binary`, `none`),
/// letting the caller skip emitting an override it could never resolve.
pub fn binstall_pkg_fmt(format: &str) -> Option<&'static str> {
    match format {
        "tar.gz" | "tgz" => Some("tgz"),
        "tar.xz" | "txz" => Some("txz"),
        "tar.zst" | "tzst" => Some("tzstd"),
        "tar.bz2" | "tbz2" => Some("tbz2"),
        "tar" => Some("tar"),
        "zip" => Some("zip"),
        "bin" => Some("bin"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::context::{Context, ContextOptions};

    fn ctx() -> Context {
        let config = Config {
            project_name: "anodizer".to_string(),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        ctx.template_vars_mut().set("Version", "1.2.3");
        ctx
    }

    /// The derived asset name is what binstall and the install script fetch;
    /// it has to spell the file the archive stage writes, `.exe` included.
    #[test]
    fn a_binary_format_asset_name_carries_the_windows_suffix() {
        let mut c = ctx();
        let name = render_archive_asset_name_with_variant(
            &mut c,
            "{{ ProjectName }}_{{ Os }}_{{ Arch }}",
            "x86_64-pc-windows-msvc",
            crate::artifact::FORMAT_BINARY,
            None,
        )
        .unwrap();
        assert_eq!(name, "anodizer_windows_amd64.exe");
    }

    #[test]
    fn a_stem_already_ending_in_exe_is_not_doubled() {
        assert_eq!(
            binary_output_name("app.exe".to_string(), "x86_64-pc-windows-msvc"),
            "app.exe"
        );
        assert_eq!(
            binary_output_name("app".to_string(), "x86_64-unknown-linux-gnu"),
            "app"
        );
    }

    #[test]
    fn seeds_os_arch_target() {
        let mut c = ctx();
        seed_target_vars(&mut c, "x86_64-unknown-linux-gnu");
        assert_eq!(c.template_vars().get("Os").unwrap(), "linux");
        assert_eq!(c.template_vars().get("Arch").unwrap(), "amd64");
        assert_eq!(
            c.template_vars().get("Target").unwrap(),
            "x86_64-unknown-linux-gnu"
        );
        // amd64 seeds the unified "v1" baseline; the default template's
        // `Amd64 != "v1"` guard still emits nothing, so the asset name is
        // unchanged while `{{ Amd64 }}` matches the build/installer policies.
        assert_eq!(c.template_vars().get("Amd64").unwrap(), "v1");
        assert_eq!(c.template_vars().get("Arm").unwrap(), "");
    }

    /// `Abi` is seeded wherever the archive naming scope is: the stem render,
    /// the derived asset name binstall and the install script read, and the
    /// cloned scope a binary signature is named under.
    #[test]
    fn the_archive_naming_scope_carries_the_abi() {
        const TEMPLATE: &str = "{{ .ProjectName }}-{{ .Os }}-{{ .Arch }}-{{ .Abi }}";
        let mut c = ctx();
        assert_eq!(
            render_archive_stem(&mut c, TEMPLATE, "x86_64-unknown-linux-musl").unwrap(),
            "anodizer-linux-amd64-musl"
        );
        assert_eq!(
            render_archive_asset_name_with_variant(
                &mut c,
                TEMPLATE,
                "x86_64-unknown-linux-gnu",
                "tar.gz",
                Some("v3"),
            )
            .unwrap(),
            "anodizer-linux-amd64-gnu.tar.gz"
        );
        assert_eq!(
            render_archive_asset_name_with_variant(
                &mut c,
                TEMPLATE,
                "aarch64-apple-darwin",
                "tar.gz",
                None
            )
            .unwrap(),
            "anodizer-darwin-arm64-.tar.gz"
        );
        let mut vars = c.template_vars().clone();
        seed_archive_name_vars(
            &mut vars,
            "x86_64-pc-windows-msvc",
            "anodizer",
            "anodizer",
            None,
        );
        assert_eq!(vars.get("Abi").map(String::as_str), Some("msvc"));
    }

    #[test]
    fn armv7_splits_arch_and_arm() {
        // The ARM split: Arch reduces to "arm", Arm carries the digit, so the
        // default template's `{{ .Arch }}v{{ .Arm }}` renders "armv7" (not
        // "armv7v7"). Mirrors stage-snapcraft's tested invariant.
        let mut c = ctx();
        seed_target_vars(&mut c, "armv7-unknown-linux-gnueabihf");
        assert_eq!(c.template_vars().get("Arch").unwrap(), "arm");
        assert_eq!(c.template_vars().get("Arm").unwrap(), "7");
        assert_eq!(c.template_vars().get("Amd64").unwrap(), "");
    }

    #[test]
    fn mips_carries_no_variant_suffix() {
        // mips go-arch lives entirely in Arch; Mips stays empty so the
        // `{% if Mips %}` guard adds no suffix the asset name never had.
        let mut c = ctx();
        seed_target_vars(&mut c, "mips-unknown-linux-gnu");
        assert_eq!(c.template_vars().get("Arch").unwrap(), "mips");
        assert_eq!(c.template_vars().get("Mips").unwrap(), "");
    }

    #[test]
    fn variant_vars_reset_between_targets() {
        let mut c = ctx();
        seed_target_vars(&mut c, "armv7-unknown-linux-gnueabihf");
        assert_eq!(c.template_vars().get("Arm").unwrap(), "7");
        // Re-seed a non-arm target: the stale Arm value AND the reduced Arch
        // must clear back to the new target's go-arch.
        seed_target_vars(&mut c, "x86_64-unknown-linux-gnu");
        assert_eq!(c.template_vars().get("Arm").unwrap(), "");
        assert_eq!(c.template_vars().get("Arch").unwrap(), "amd64");
    }

    #[test]
    fn amd64_variant_var_is_arch_gated() {
        // The untagged fallback is ARCH-GATED, not unconditional: only an
        // amd64 binary falls back to the "v1" baseline; a non-amd64 binary
        // must seed the empty string (the level is an x86-64 dimension), or
        // a template's `{% if Amd64 %}` clause would fire on ARM assets. A
        // "simplified" unconditional `unwrap_or("v1")` fails the arm cases.
        let cases: [(&str, Option<&str>, &str); 4] = [
            ("arm64", None, ""),
            ("armv7", None, ""),
            ("amd64", None, "v1"),
            ("amd64", Some("v3"), "v3"),
        ];
        let mut c = ctx();
        for (arch, variant, expected) in cases {
            seed_amd64_variant_var(c.template_vars_mut(), arch, variant);
            assert_eq!(
                c.template_vars().get("Amd64").unwrap(),
                expected,
                "Amd64 for arch={arch} variant={variant:?}"
            );
        }
    }

    #[test]
    fn default_template_renders_goreleaser_stem() {
        let mut c = ctx();
        let stem =
            render_archive_stem(&mut c, DEFAULT_NAME_TEMPLATE, "aarch64-apple-darwin").unwrap();
        assert_eq!(stem, "anodizer_1.2.3_darwin_arm64");
    }

    #[test]
    fn custom_template_renders_with_format_ext() {
        let mut c = ctx();
        let name = render_archive_asset_name_with_variant(
            &mut c,
            "{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}",
            "x86_64-pc-windows-msvc",
            "zip",
            None,
        )
        .unwrap();
        assert_eq!(name, "anodizer-1.2.3-windows-amd64.zip");
    }

    /// Byte-identity regression matrix: the default `name_template` rendered
    /// through `seed_target_vars` must equal the asset names the archive stage
    /// has always produced. The reference column is the historical (HEAD)
    /// behavior — `Os`/`Arch` from `map_target` with EVERY micro-arch variant
    /// var empty at archive time (the build stage reset them before archiving,
    /// and Mips was never set). 32-bit ARM is the regression that motivated this
    /// matrix: it must stay single-`armv7`, never `armv7v7`.
    #[test]
    fn default_template_byte_identical_to_head_for_every_arch() {
        let cases: &[(&str, &str)] = &[
            // 32-bit ARM — the regression. Single armv7/armv6, no doubling.
            (
                "armv7-unknown-linux-gnueabihf",
                "anodizer_1.2.3_linux_armv7",
            ),
            (
                "armv6-unknown-linux-gnueabihf",
                "anodizer_1.2.3_linux_armv6",
            ),
            // MIPS — no added `_mips…` suffix.
            ("mips-unknown-linux-gnu", "anodizer_1.2.3_linux_mips"),
            ("mipsel-unknown-linux-gnu", "anodizer_1.2.3_linux_mipsel"),
            (
                "mips64-unknown-linux-gnuabi64",
                "anodizer_1.2.3_linux_mips64",
            ),
            (
                "mips64el-unknown-linux-gnuabi64",
                "anodizer_1.2.3_linux_mips64el",
            ),
            // i686 — go-arch 386.
            ("i686-unknown-linux-gnu", "anodizer_1.2.3_linux_386"),
            // The 6 standard triples — unchanged baseline.
            ("x86_64-unknown-linux-gnu", "anodizer_1.2.3_linux_amd64"),
            ("aarch64-unknown-linux-gnu", "anodizer_1.2.3_linux_arm64"),
            ("x86_64-apple-darwin", "anodizer_1.2.3_darwin_amd64"),
            ("aarch64-apple-darwin", "anodizer_1.2.3_darwin_arm64"),
            ("x86_64-pc-windows-msvc", "anodizer_1.2.3_windows_amd64"),
            ("aarch64-pc-windows-msvc", "anodizer_1.2.3_windows_arm64"),
        ];
        for (target, expected) in cases {
            let mut c = ctx();
            let stem = render_archive_stem(&mut c, DEFAULT_NAME_TEMPLATE, target).unwrap();
            assert_eq!(
                &stem, expected,
                "default-template asset stem for {target} must match HEAD"
            );
        }
    }

    /// Independent confirmation that the reference column above equals what the
    /// HEAD seeding produced: render the SAME default template with `Os`/`Arch`
    /// from `map_target` and all micro-arch variants forced empty (the literal
    /// HEAD archive-time state), and assert the new `seed_target_vars` path
    /// renders the identical string for every target.
    #[test]
    fn new_seeding_equals_head_seeding_per_target() {
        let targets = [
            "armv7-unknown-linux-gnueabihf",
            "armv6-unknown-linux-gnueabihf",
            "mips-unknown-linux-gnu",
            "mipsel-unknown-linux-gnu",
            "mips64-unknown-linux-gnuabi64",
            "i686-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        ];
        for target in targets {
            // HEAD reference: map_target's Os/Arch, all variants "".
            let (os, arch) = crate::target::map_target(target);
            let mut head = ctx();
            {
                let v = head.template_vars_mut();
                v.set("Os", &os);
                v.set("Arch", &arch);
                v.set("Target", target);
                v.set("Arm", "");
                v.set("Arm64", "");
                v.set("Amd64", "");
                v.set("Mips", "");
                v.set("I386", "");
            }
            let head_stem = head.render_template(DEFAULT_NAME_TEMPLATE).unwrap();

            // New path.
            let mut new = ctx();
            let new_stem = render_archive_stem(&mut new, DEFAULT_NAME_TEMPLATE, target).unwrap();

            assert_eq!(
                head_stem, new_stem,
                "new seed_target_vars must be byte-identical to HEAD for {target}"
            );
        }
    }

    #[test]
    fn archive_defaults_end_with_full_micro_arch_suffix() {
        // The Linux-capable archive defaults carry the FULL Arm/Mips/Amd64
        // suffix; both must keep it as their literal trailing clause so the
        // makeself stage (which composes from the same const) stays
        // byte-identical to them.
        assert!(DEFAULT_NAME_TEMPLATE.ends_with(MICRO_ARCH_VARIANT_SUFFIX));
        assert!(DEFAULT_BINARY_NAME_TEMPLATE.ends_with(MICRO_ARCH_VARIANT_SUFFIX));
    }

    /// Every default template's "suppress the baseline" guard reads the same
    /// level the packagers compare against, so a change to the baseline moves
    /// the asset names and the deb `arch_variant` together.
    #[test]
    fn the_baseline_amd64_level_is_spelled_once() {
        let guard = format!("Amd64 != \"{AMD64_BASELINE_VARIANT}\"");
        assert!(
            INSTALLER_AMD64_VARIANT_SUFFIX.contains(&guard),
            "installer suffix must guard on the baseline const: {INSTALLER_AMD64_VARIANT_SUFFIX}"
        );
        assert!(
            MICRO_ARCH_VARIANT_SUFFIX.contains(&guard),
            "full suffix must guard on the baseline const: {MICRO_ARCH_VARIANT_SUFFIX}"
        );
    }

    #[test]
    fn installer_amd64_suffix_is_the_tail_of_the_full_suffix() {
        // The macOS/Windows installer family appends only the amd64 clause; it
        // must remain a true subset of the full suffix so the two families
        // disambiguate amd64 identically.
        assert!(MICRO_ARCH_VARIANT_SUFFIX.ends_with(INSTALLER_AMD64_VARIANT_SUFFIX));
    }

    #[test]
    fn variant_vars_mips_stays_empty_for_every_mips_goarch() {
        // Arch already carries the whole mips token, so a seeded Mips would
        // render the doubled `…_mips64el_mips64el` default filename.
        use crate::template::TemplateVars;
        for target in [
            "mips-unknown-linux-gnu",
            "mipsel-unknown-linux-gnu",
            "mips64-unknown-linux-gnuabi64",
            "mips64el-unknown-linux-gnuabi64",
        ] {
            let mut v = TemplateVars::new();
            seed_variant_vars(&mut v, target, None);
            assert_eq!(
                v.get("Mips").map(String::as_str),
                Some(""),
                "Mips must stay empty for {target}"
            );
        }
    }

    #[test]
    fn variant_vars_untagged_x86_64_seeds_amd64_baseline() {
        use crate::template::TemplateVars;
        let mut v = TemplateVars::new();
        seed_variant_vars(&mut v, "x86_64-unknown-linux-gnu", None);
        assert_eq!(v.get("Amd64").map(String::as_str), Some("v1"));
        // A tagged variant overrides the baseline.
        seed_variant_vars(&mut v, "x86_64-unknown-linux-gnu", Some("v3"));
        assert_eq!(v.get("Amd64").map(String::as_str), Some("v3"));
    }

    #[test]
    fn variant_vars_family_levels_and_reset() {
        use crate::template::TemplateVars;
        let mut v = TemplateVars::new();
        seed_variant_vars(&mut v, "aarch64-unknown-linux-gnu", None);
        assert_eq!(v.get("Arm64").map(String::as_str), Some("v8"));
        seed_variant_vars(&mut v, "i686-unknown-linux-gnu", None);
        assert_eq!(v.get("I386").map(String::as_str), Some("sse2"));
        assert_eq!(v.get("Arm64").map(String::as_str), Some(""));
    }

    #[test]
    fn variant_vars_seed_the_ppc64_and_riscv64_baselines_and_reset_them() {
        use crate::template::TemplateVars;
        let mut v = TemplateVars::new();
        for target in [
            "powerpc64-unknown-linux-gnu",
            "powerpc64le-unknown-linux-gnu",
        ] {
            seed_variant_vars(&mut v, target, None);
            assert_eq!(
                v.get("Ppc64").map(String::as_str),
                Some(PPC64_BASELINE_VARIANT),
                "{target}"
            );
            assert_eq!(v.get("Riscv64").map(String::as_str), Some(""), "{target}");
        }
        seed_variant_vars(&mut v, "riscv64gc-unknown-linux-gnu", None);
        assert_eq!(
            v.get("Riscv64").map(String::as_str),
            Some(RISCV64_BASELINE_VARIANT)
        );
        assert_eq!(v.get("Ppc64").map(String::as_str), Some(""));
        seed_variant_vars(&mut v, "x86_64-unknown-linux-gnu", None);
        assert_eq!(v.get("Riscv64").map(String::as_str), Some(""));
        assert_eq!(v.get("Ppc64").map(String::as_str), Some(""));
    }

    #[test]
    fn variant_vars_arm_stays_empty_for_every_arm_token() {
        // Consumers of this policy carry the composite armv7/armv6 token in
        // `Arch`, so a seeded Arm would render the doubled `…_armv7v7.run`
        // default filename — the same doubling class the Mips guard checks.
        use crate::template::TemplateVars;
        for target in [
            "armv7-unknown-linux-gnueabihf",
            "armv7l-unknown-linux-gnueabihf",
            "armv6-unknown-linux-gnueabihf",
            "arm-unknown-linux-gnueabi",
        ] {
            let mut v = TemplateVars::new();
            seed_variant_vars(&mut v, target, None);
            assert_eq!(
                v.get("Arm").map(String::as_str),
                Some(""),
                "Arm must stay empty for {target}"
            );
        }
    }

    #[test]
    fn untagged_x86_64_renders_amd64_baseline_identically_across_policies() {
        // The unified baseline: the same untagged x86_64 binary renders
        // `{{ Amd64 }}` as "v1" through every seeding path — the archive
        // policy (seed_target_vars), the build/makeself/appimage policy
        // (seed_variant_vars), and the installer-stage policy
        // (seed_amd64_variant_var, used by msi/dmg/pkg/nsis/flatpak/nfpm/snap).
        use crate::template::TemplateVars;
        let target = "x86_64-unknown-linux-gnu";

        let mut archive = ctx();
        seed_target_vars(&mut archive, target);
        let archive_val = archive.template_vars().get("Amd64").cloned().unwrap();

        let mut build_vars = TemplateVars::new();
        seed_variant_vars(&mut build_vars, target, None);
        let build_val = build_vars.get("Amd64").cloned().unwrap();

        let mut installer_vars = TemplateVars::new();
        seed_amd64_variant_var(&mut installer_vars, "amd64", None);
        let installer_val = installer_vars.get("Amd64").cloned().unwrap();

        assert_eq!(archive_val, "v1");
        assert_eq!(build_val, archive_val);
        assert_eq!(installer_val, archive_val);
    }

    #[test]
    fn untagged_x86_64_default_archive_name_stays_suffix_free() {
        // The "v1" baseline must never appear in a default asset name — the
        // `Amd64 != "v1"` guard suppresses it, so the historical name holds.
        let mut c = ctx();
        let stem =
            render_archive_stem(&mut c, DEFAULT_NAME_TEMPLATE, "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(stem, "anodizer_1.2.3_linux_amd64");
    }

    #[test]
    fn pkg_fmt_maps_known_formats() {
        assert_eq!(binstall_pkg_fmt("tar.gz"), Some("tgz"));
        assert_eq!(binstall_pkg_fmt("zip"), Some("zip"));
        assert_eq!(binstall_pkg_fmt("tar.xz"), Some("txz"));
        assert_eq!(binstall_pkg_fmt("binary"), None);
        assert_eq!(binstall_pkg_fmt("none"), None);
    }

    /// A `--crate` run names its archive as the run of every crate does: two
    /// crates with a binary each are named per crate whichever one is selected,
    /// and a library crate beside one binary crate leaves the project name.
    #[test]
    fn the_per_crate_name_decision_does_not_read_the_crate_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let krate = |name: &str, bin: bool| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n"),
            )
            .unwrap();
            let file = if bin { "main.rs" } else { "lib.rs" };
            std::fs::write(dir.join("src").join(file), "").unwrap();
            crate::config::CrateConfig {
                name: name.to_string(),
                path: dir.to_string_lossy().into_owned(),
                ..Default::default()
            }
        };
        for (crates, multi) in [
            (vec![krate("core", true), krate("app", true)], true),
            (vec![krate("lib", false), krate("cli", true)], false),
        ] {
            for selected in [vec![], vec![crates[1].name.clone()]] {
                let config = Config {
                    project_name: "demo".to_string(),
                    crates: crates.clone(),
                    ..Default::default()
                };
                let ctx = Context::new(
                    config,
                    ContextOptions {
                        selected_crates: selected.clone(),
                        ..Default::default()
                    },
                );
                assert_eq!(
                    archives_more_than_one_crate(&ctx),
                    multi,
                    "selected {selected:?}"
                );
                assert_eq!(
                    config_archives_more_than_one_crate(&ctx),
                    multi,
                    "selected {selected:?}"
                );
            }
        }
    }

    /// A workspace run sees the crates of the other workspaces that publish
    /// into the same release: `--workspace ws2` names app's archive per crate
    /// when `ws` releases core under the same repository and tag family, and
    /// keeps the project name when the families differ or app has no release.
    #[test]
    fn a_workspace_run_counts_the_crates_that_share_its_release() {
        let tmp = tempfile::tempdir().unwrap();
        let krate = |name: &str, tag: &str, release: bool| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n"),
            )
            .unwrap();
            std::fs::write(dir.join("src/main.rs"), "").unwrap();
            crate::config::CrateConfig {
                name: name.to_string(),
                path: dir.to_string_lossy().into_owned(),
                tag_template: Some(tag.to_string()),
                release: release.then(Default::default),
                ..Default::default()
            }
        };
        for (core_tag, app_release, multi) in [
            ("v{{ Version }}", true, true),
            ("core-v{{ Version }}", true, false),
            ("v{{ Version }}", false, false),
        ] {
            let core = krate("core", core_tag, true);
            let app = krate("app", "v{{ Version }}", app_release);
            let config = Config {
                project_name: "demo".to_string(),
                crates: vec![app.clone()],
                repository_crates: Some(vec![core, app]),
                ..Default::default()
            };
            let ctx = Context::new(config, ContextOptions::default());
            assert_eq!(
                archives_more_than_one_crate(&ctx),
                multi,
                "core tag {core_tag}"
            );
            assert_eq!(
                config_archives_more_than_one_crate(&ctx),
                multi,
                "core tag {core_tag}"
            );
        }
    }

    /// Every stage that names an artifact after its crate (`ProjectName`
    /// rebound to the crate's name) decides it over the universe through
    /// `Config::several_crates_produce`, so no `--crate` run renames an asset.
    #[test]
    fn every_per_crate_name_decision_reads_the_universe_not_the_selection() {
        let mut deciders = 0;
        for source in crate::test_helpers::test_sources::production_corpus() {
            for body in &source.bodies {
                // A rebind to a crate's name, not the restore of the saved
                // project name after the loop.
                let rebinds = body.split(".set(\"ProjectName\", &").skip(1).any(|rest| {
                    ![
                        "original_project_name",
                        "saved_project_name",
                        "project_name)",
                        "config.project_name",
                    ]
                    .iter()
                    .any(|restore| rest.starts_with(restore))
                });
                if !rebinds && !body.contains("let multi_crate =") {
                    continue;
                }
                deciders += 1;
                assert!(
                    body.contains("several_crates_produce(")
                        || body.contains("archives_more_than_one_crate("),
                    "{}: a per-crate name is not decided through several_crates_produce",
                    source.path.display()
                );
            }
        }
        assert!(deciders >= 8, "read {deciders} per-crate name decisions");
    }

    /// Bodies that compose an archive name whose `ProjectName` their caller
    /// binds through `archive_project_name`, each with its reason.
    const NAMED_BY_CALLER: &[(&str, &str, &str)] = &[(
        "crates/stage-archive/src/plan.rs",
        "seed_target_context",
        "the archive stage's run binds ProjectName through archive_project_name before it plans",
    )];

    /// Every production body that composes an archive asset name (seeds the
    /// archive naming scope, renders a name or picks the default template)
    /// binds `ProjectName` through `archive_project_name`, so the installer,
    /// binstall, a binary signature and the archive stage name one asset
    /// alike.
    #[test]
    fn every_archive_name_renderer_binds_the_project_name_through_the_one_decision() {
        const COMPOSERS: &[&str] = &[
            "seed_archive_name_vars(",
            "render_archive_asset_name_with_variant(",
            "render_archive_stem(",
            "default_archive_name_template(",
        ];
        let fn_name = |body: &str| {
            body.split("fn ")
                .nth(1)
                .and_then(|rest| rest.split(['(', '<']).next())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut renderers = 0;
        let mut listed_seen = Vec::new();
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.ends_with("core/src/archive_name.rs") {
                continue;
            }
            for body in &source.bodies {
                if !COMPOSERS.iter().any(|c| body.contains(c)) {
                    continue;
                }
                renderers += 1;
                let name = fn_name(body);
                if let Some(entry) = NAMED_BY_CALLER
                    .iter()
                    .find(|(file, f, _)| path.ends_with(file) && *f == name)
                {
                    listed_seen.push(entry.1);
                    continue;
                }
                assert!(
                    body.contains("archive_project_name("),
                    "{path}: `{name}` composes an archive name without archive_project_name"
                );
            }
        }
        for (_, f, _) in NAMED_BY_CALLER {
            assert!(listed_seen.contains(f), "stale NAMED_BY_CALLER entry {f}");
        }
        assert!(renderers >= 3, "read {renderers} archive name renderers");
    }

    /// The decision's two answers: a crate's name when several crates
    /// archive or the crates tag separately, the project's name otherwise.
    #[test]
    fn the_archive_project_name_is_the_crate_only_when_crates_are_told_apart() {
        let krate = |name: &str, tag: &str| crate::config::CrateConfig {
            name: name.to_string(),
            tag_template: Some(tag.to_string()),
            ..Default::default()
        };
        for (crates, multi, expected) in [
            (vec![krate("app", "v{{ Version }}")], false, "demo"),
            (vec![krate("app", "v{{ Version }}")], true, "app"),
            (
                vec![
                    krate("lib", "v{{ Version }}"),
                    krate("app", "v{{ Version }}"),
                ],
                false,
                "demo",
            ),
            (
                vec![
                    krate("lib", "lib-v{{ Version }}"),
                    krate("app", "app-v{{ Version }}"),
                ],
                false,
                "app",
            ),
        ] {
            let ctx = Context::new(
                Config {
                    project_name: "demo".to_string(),
                    crates,
                    ..Default::default()
                },
                ContextOptions::default(),
            );
            assert_eq!(archive_project_name(&ctx, "app", multi), expected);
        }
    }
}
