//! Wheel construction: platform-tag derivation from binary inspection and
//! deterministic PEP 427 wheel assembly.
//!
//! The platform tag is derived from the artifact's target triple plus the
//! binary's own bytes — the minimum glibc version of an ELF, the Mach-O deployment
//! target — so the wheel never claims broader compatibility than the binary
//! actually has. Wheel bytes are deterministic: entries are written in
//! sorted order, deflate-compressed, with every mtime pinned to the commit
//! timestamp.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use sha2::{Digest as _, Sha256};

use super::pep::escape_distribution_name;

/// macOS deployment-target fallback when the Mach-O declares no version
/// load command, keyed by arch: Intel builds default to the 10.12 minimum
/// Rust itself targets; arm64 hardware starts at Big Sur.
const MACOS_FALLBACK_X86_64: (u16, u16) = (10, 12);
const MACOS_FALLBACK_ARM64: (u16, u16) = (11, 0);

/// Lowest glibc pair a `manylinux` tag may claim: the PEP 513 manylinux1
/// baseline (`glibc 2.5`). A gnu binary whose only glibc requirement is the
/// ancient x86_64 baseline symbol `GLIBC_2.2.5` derives `(2, 2)` after the
/// third component is dropped — but `manylinux_2_2` is below every
/// recognized manylinux platform, so pip/packaging would not match it. The
/// tag is raised to this pair so such a binary tags `manylinux_2_5` (which
/// it genuinely runs on) instead of an unrecognized `manylinux_2_2`.
const MANYLINUX_GLIBC_MINIMUM: (u64, u64) = (2, 5);

/// Lowest manylinux glibc pair a *fully-static* gnu binary may claim for
/// `arch`. A static binary imports no versioned glibc symbol, so it runs on any
/// glibc host — but the tag's arch must actually exist at that manylinux level.
/// manylinux1 (`2_5`) and manylinux2010 (`2_12`) are x86-only; aarch64's first
/// manylinux profile is manylinux2014 (`2_17`), so a static aarch64 binary
/// is raised to `2_17` (a `manylinux_2_5_aarch64` tag names a platform pip never
/// enumerates). x86_64/i686 are raised to the manylinux1 baseline.
fn static_manylinux_minimum(arch: &str) -> (u64, u64) {
    match arch {
        "aarch64" => (2, 17),
        _ => MANYLINUX_GLIBC_MINIMUM,
    }
}

/// Inspection-derived traits of one built binary, separated from the file
/// I/O so tag derivation is unit-testable on injected values.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BinaryTraits {
    /// Maximum glibc requirement `(major, minor)` found in an ELF's dynamic
    /// symbols. `None` for non-ELF or fully-static binaries.
    pub glibc: Option<(u64, u64)>,
    /// Mach-O minimum macOS version `(major, minor)`. `None` when the load
    /// command is absent or the file is not Mach-O.
    pub macos_min: Option<(u16, u16)>,
    /// `true` when the bytes are a Mach-O object (thin or fat). Distinguishes
    /// a healthy Mach-O missing its version load command (`macos_min: None`,
    /// fallback OK) from a non-Mach-O artifact routed under a darwin triple
    /// (the wrong binary — a hard error, mirroring the gnu glibc check).
    pub macho: bool,
    /// `true` for a universal (fat) Mach-O serving multiple arches.
    pub universal: bool,
    /// `true` when the bytes begin with the ELF magic. A gnu-target binary that
    /// is not an ELF is the wrong binary; combined with `dynamically_linked` it
    /// distinguishes a legitimately-static ELF (no glibc requirement) from a
    /// non-ELF artifact routed under a gnu triple.
    pub elf: bool,
    /// `true` when the ELF carries a `PT_INTERP` segment (a dynamic loader).
    /// A dynamically linked gnu binary always imports versioned glibc symbols,
    /// so `glibc: None` with `dynamically_linked: true` is the wrong (or
    /// verneed-stripped) binary; `glibc: None` with `false` is a fully-static
    /// binary that genuinely needs no glibc.
    pub dynamically_linked: bool,
}

/// Inspect a binary's bytes for the traits [`platform_tag`] consumes.
pub(crate) fn inspect_binary(bytes: &[u8], universal: bool) -> Result<BinaryTraits> {
    let glibc = anodizer_core::libc_check::max_glibc_requirement(bytes)
        .context("pypi: inspect ELF glibc requirement")?
        .map(|v| {
            let mut parts = v.raw().split('.');
            let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(2);
            let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
            (major, minor)
        });
    let macos_min = anodizer_core::macho_check::macho_min_os_version(bytes)
        .context("pypi: inspect Mach-O minimum OS version")?;
    Ok(BinaryTraits {
        glibc,
        macos_min,
        macho: anodizer_core::macho_check::is_macho(bytes),
        universal,
        elf: bytes.starts_with(b"\x7fELF"),
        dynamically_linked: anodizer_core::elf::is_dynamically_linked_bytes(bytes),
    })
}

/// Map a target-triple architecture to the wheel arch token.
fn wheel_arch(triple: &str) -> Result<&'static str> {
    let arch = triple.split('-').next().unwrap_or_default();
    Ok(match arch {
        "x86_64" => "x86_64",
        "i686" | "i586" => "i686",
        "aarch64" | "arm64" => "aarch64",
        other => bail!(
            "pypi: target '{triple}' has architecture '{other}' with no wheel arch \
             token (supported: x86_64, i686, aarch64)"
        ),
    })
}

/// Derive the wheel platform tag for one binary from its target triple and
/// inspected traits.
///
/// | target family | tag |
/// |---|---|
/// | `*-linux-gnu*` (dynamic) | `manylinux_<glibc maj>_<min>_<arch>` (from the binary's minimum glibc version) |
/// | `*-linux-gnu*` (fully static) | `manylinux_<minimum>_<arch>` (arch-aware minimum: `2_5` x86, `2_17` aarch64) |
/// | `*-linux-musl*` | `musllinux_1_2_<arch>` |
/// | `*-apple-darwin` (thin) | `macosx_<minos maj>_<min>_<x86_64\|arm64>` |
/// | `*-apple-darwin` (fat) | `macosx_<minos maj>_<min>_universal2` |
/// | `darwin-universal` (synthetic lipo target) | `macosx_<minos maj>_<min>_universal2` |
/// | `x86_64-pc-windows-*` | `win_amd64` |
/// | `i686-pc-windows-*` | `win32` |
/// | `aarch64-pc-windows-*` | `win_arm64` |
///
/// A gnu-target binary with no glibc requirement is only accepted when it is a
/// fully-static ELF (no `PT_INTERP` — anodizer's default build): it imports no
/// versioned glibc symbol and runs on any glibc host, so it tags at an
/// arch-aware manylinux minimum. A *dynamically linked* gnu binary always imports
/// versioned glibc symbols, so a missing requirement there (or a non-ELF under
/// a gnu triple) means the artifact is not the gnu binary it claims to be, and
/// the tag hard-errors.
pub(crate) fn platform_tag(triple: &str, traits: &BinaryTraits) -> Result<String> {
    if triple.contains("windows") {
        return Ok(match triple.split('-').next().unwrap_or_default() {
            "x86_64" => "win_amd64".to_string(),
            "i686" | "i586" => "win32".to_string(),
            "aarch64" => "win_arm64".to_string(),
            other => bail!("pypi: windows target '{triple}' (arch '{other}') has no wheel tag"),
        });
    }
    if triple.contains("apple-darwin") || triple == "darwin-universal" {
        let arch = triple.split('-').next().unwrap_or_default();
        // The lipo'd fat binary carries the synthetic target `darwin-universal`
        // (no arch prefix), so it is universal2 by construction regardless of
        // the caller's selection flag — an archive `format: binary` clone would
        // select it as a plain UploadableBinary with `universal = false`, yet it
        // is still the fat artifact. Fold that into one local so both the minos
        // fallback and the arch token agree.
        let universal = traits.universal || triple == "darwin-universal";
        // A non-Mach-O artifact under a darwin triple is the wrong binary:
        // hard-error rather than shipping an immutable wheel with a guessed
        // fallback tag. A healthy Mach-O missing its version load command
        // (`macos_min: None` but `macho: true`) still falls back below.
        if !traits.macho {
            bail!(
                "pypi: binary for darwin target '{triple}' is not a Mach-O object — \
                 a macOS artifact always is, so this looks like the wrong binary for \
                 the target"
            );
        }
        let (maj, min) = traits
            .macos_min
            .unwrap_or(if universal || arch == "aarch64" {
                MACOS_FALLBACK_ARM64
            } else {
                MACOS_FALLBACK_X86_64
            });
        // macOS 11+ wheels carry a `_0` minor: pip/packaging only enumerate
        // `macosx_<major>_0` platform tags for Big Sur and later, so a real
        // `minos` of e.g. 11.2 must tag `macosx_11_0` or the wheel is
        // uninstallable (maturin/cibuildwheel apply the same clamp).
        let min = if maj >= 11 { 0 } else { min };
        let arch_token = if universal {
            "universal2"
        } else {
            match arch {
                "x86_64" => "x86_64",
                "aarch64" | "arm64" => "arm64",
                other => bail!("pypi: darwin target '{triple}' (arch '{other}') has no wheel tag"),
            }
        };
        return Ok(format!("macosx_{maj}_{min}_{arch_token}"));
    }
    if triple.contains("linux") {
        let arch = wheel_arch(triple)?;
        if triple.contains("musl") {
            return Ok(format!("musllinux_1_2_{arch}"));
        }
        if triple.contains("gnu") {
            return match traits.glibc {
                Some((maj, min)) => {
                    // Raise below-baseline pairs (e.g. `2.2` from the truncated
                    // `GLIBC_2.2.5` baseline symbol) up to the manylinux1
                    // baseline — `manylinux_2_2` is below any recognized
                    // manylinux platform.
                    let (maj, min) = if (maj, min) < MANYLINUX_GLIBC_MINIMUM {
                        MANYLINUX_GLIBC_MINIMUM
                    } else {
                        (maj, min)
                    };
                    Ok(format!("manylinux_{maj}_{min}_{arch}"))
                }
                // A fully-static ELF (no `PT_INTERP`) imports no versioned
                // glibc symbol, so "no GLIBC_* requirement" is correct, not a
                // wrong-binary tell — anodizer ships fully-static linux-gnu
                // binaries. It runs on any glibc host; tag at the arch's lowest
                // manylinux minimum.
                None if traits.elf && !traits.dynamically_linked => {
                    let (maj, min) = static_manylinux_minimum(arch);
                    Ok(format!("manylinux_{maj}_{min}_{arch}"))
                }
                // A dynamically linked gnu ELF always imports versioned glibc
                // symbols; their absence means a stripped verneed. A non-ELF
                // under a gnu triple is likewise the wrong binary. Either way,
                // no trustworthy manylinux minimum can be derived — hard-error
                // rather than ship an immutable wheel with a guessed tag.
                None => bail!(
                    "pypi: binary for gnu target '{triple}' declares no GLIBC_* \
                     requirement and is not a fully-static ELF \
                     (elf={}, dynamically_linked={}) — a dynamically linked gnu \
                     binary always imports versioned glibc symbols, so this \
                     looks like the wrong binary for the target",
                    traits.elf,
                    traits.dynamically_linked
                ),
            };
        }
        bail!("pypi: linux target '{triple}' is neither gnu nor musl — no wheel tag mapping");
    }
    bail!("pypi: target '{triple}' has no wheel platform-tag mapping")
}

/// Everything needed to assemble one wheel, resolved from config + context
/// by the publisher before any file I/O.
#[derive(Debug, Clone)]
pub(crate) struct WheelSpec {
    /// Display-form project name (as configured, e.g. `My-Tool`).
    pub name: String,
    /// PEP 440 version.
    pub version: String,
    /// Wheel platform tag (e.g. `manylinux_2_28_x86_64`).
    pub platform_tag: String,
    /// `Metadata-Version` reported in the upload form. `2.1` for wheels
    /// (anodizer renders their METADATA itself); for an sdist it is parsed
    /// from the maturin-built tarball's own `PKG-INFO` so the form matches
    /// the file Warehouse validates it against.
    pub metadata_version: String,
    /// Executable filename inside `.data/scripts/` (keeps `.exe` on windows).
    pub bin_name: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    /// `Description-Content-Type` header for the long-description body.
    /// `None` (and thus no header) whenever `description` is `None`.
    pub description_content_type: Option<String>,
    pub author: Option<String>,
    pub author_email: Option<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
    /// Extra `Project-URL` links as `(label, url)` pairs, already in the order
    /// they should render (the publisher supplies them sorted by label).
    pub project_urls: Vec<(String, String)>,
    pub requires_python: Option<String>,
    pub keywords: Vec<String>,
    pub classifiers: Vec<String>,
}

/// PEP 427 wheel filename: `{escaped}-{version}-py3-none-{tag}.whl`. Free
/// function so the filename a publish WILL produce can be derived without
/// assembling a full [`WheelSpec`] (the reconcile index comparison needs only
/// name + version + tag).
pub(crate) fn wheel_filename(name: &str, version: &str, platform_tag: &str) -> String {
    format!(
        "{}-{}-py3-none-{}.whl",
        escape_distribution_name(name),
        version,
        platform_tag
    )
}

impl WheelSpec {
    /// PEP 427 wheel filename: `{escaped}-{version}-py3-none-{tag}.whl`.
    pub(crate) fn filename(&self) -> String {
        wheel_filename(&self.name, &self.version, &self.platform_tag)
    }

    /// `<escaped>-<version>` prefix shared by the `.data` and `.dist-info`
    /// directories.
    fn prefix(&self) -> String {
        format!("{}-{}", escape_distribution_name(&self.name), self.version)
    }
}

/// Render the wheel's core METADATA (`Metadata-Version` from the spec,
/// `2.1` for a wheel).
pub(crate) fn render_metadata(spec: &WheelSpec) -> String {
    let mut out = String::new();
    out.push_str(&format!("Metadata-Version: {}\n", spec.metadata_version));
    out.push_str(&format!("Name: {}\n", spec.name));
    out.push_str(&format!("Version: {}\n", spec.version));
    if let Some(s) = &spec.summary {
        out.push_str(&format!("Summary: {}\n", s));
    }
    if let Some(a) = &spec.author {
        out.push_str(&format!("Author: {}\n", a));
    }
    if let Some(a) = &spec.author_email {
        out.push_str(&format!("Author-email: {}\n", a));
    }
    if let Some(h) = &spec.homepage {
        out.push_str(&format!("Project-URL: Homepage, {}\n", h));
    }
    for (label, url) in &spec.project_urls {
        out.push_str(&format!("Project-URL: {}, {}\n", label, url));
    }
    if let Some(l) = &spec.license {
        out.push_str(&format!("License: {}\n", l));
    }
    if !spec.keywords.is_empty() {
        out.push_str(&format!("Keywords: {}\n", spec.keywords.join(",")));
    }
    for c in &spec.classifiers {
        out.push_str(&format!("Classifier: {}\n", c));
    }
    if let Some(r) = &spec.requires_python {
        out.push_str(&format!("Requires-Python: {}\n", r));
    }
    // `Description-Content-Type` is a header, so it must precede the body: pip
    // and Warehouse read it to render the long description (Markdown vs RST vs
    // plaintext). Only meaningful when a body follows.
    if let Some(d) = &spec.description {
        if let Some(ct) = &spec.description_content_type {
            out.push_str(&format!("Description-Content-Type: {}\n", ct));
        }
        out.push('\n');
        out.push_str(d);
        if !d.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Render the `WHEEL` file for this build.
pub(crate) fn render_wheel_file(spec: &WheelSpec, generator_version: &str) -> String {
    format!(
        "Wheel-Version: 1.0\nGenerator: anodizer {}\nRoot-Is-Purelib: false\nTag: py3-none-{}\n",
        generator_version, spec.platform_tag
    )
}

/// One `RECORD` row: `path,sha256=<urlsafe-b64-nopad>,<size>`.
fn record_row(path: &str, contents: &[u8]) -> String {
    let digest = Sha256::digest(contents);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    format!("{},sha256={},{}", path, b64, contents.len())
}

/// Convert a unix timestamp to a zip mtime via the canonical clamped
/// conversion in [`anodizer_core::sde`] (shared with the source-archive and
/// release-archive writers) — an out-of-range epoch clamps into zip's
/// `1980..=2107` window instead of degrading to a wall-clock default, so a
/// wheel stays byte-reproducible even for an extreme timestamp.
fn zip_mtime(ts: Option<u64>) -> Option<zip::DateTime> {
    let (y, mo, d, h, mi, s) = anodizer_core::sde::zip_datetime_fields(ts?)?;
    zip::DateTime::from_date_and_time(y, mo, d, h, mi, s).ok()
}

/// Assemble the wheel at `out_dir/<filename>` and return its path.
///
/// Layout (entries written in sorted-path order, deterministic bytes):
///
/// ```text
/// <name>-<version>.data/scripts/<bin>        (mode 0755)
/// <name>-<version>.dist-info/METADATA
/// <name>-<version>.dist-info/RECORD          (self row last, empty hash/size)
/// <name>-<version>.dist-info/WHEEL
/// ```
pub(crate) fn build_wheel(
    spec: &WheelSpec,
    binary_bytes: &[u8],
    out_dir: &Path,
    mtime: Option<u64>,
    generator_version: &str,
) -> Result<PathBuf> {
    let prefix = spec.prefix();
    let script_path = format!("{prefix}.data/scripts/{}", spec.bin_name);
    let metadata_path = format!("{prefix}.dist-info/METADATA");
    let record_path = format!("{prefix}.dist-info/RECORD");
    let wheel_path = format!("{prefix}.dist-info/WHEEL");

    let metadata = render_metadata(spec);
    let wheel_file = render_wheel_file(spec, generator_version);

    let mut record_rows = vec![
        record_row(&script_path, binary_bytes),
        record_row(&metadata_path, metadata.as_bytes()),
        record_row(&wheel_path, wheel_file.as_bytes()),
    ];
    // The RECORD lists every entry sorted by path, with its own row (empty
    // hash/size) last — the layout pip and maturin both emit.
    record_rows.sort();
    record_rows.push(format!("{record_path},,"));
    let record = format!("{}\n", record_rows.join("\n"));

    // (path, contents, unix mode), sorted by path for deterministic entry
    // order regardless of how the list above is assembled.
    let mut entries: Vec<(&str, &[u8], u32)> = vec![
        (&script_path, binary_bytes, 0o755),
        (&metadata_path, metadata.as_bytes(), 0o644),
        (&record_path, record.as_bytes(), 0o644),
        (&wheel_path, wheel_file.as_bytes(), 0o644),
    ];
    entries.sort_by_key(|(p, _, _)| *p);

    std::fs::create_dir_all(out_dir).with_context(|| {
        format!(
            "pypi: create wheel staging dir {}",
            anodizer_core::path_util::display_path(out_dir)
        )
    })?;
    let out_path = out_dir.join(spec.filename());
    let file = std::fs::File::create(&out_path).with_context(|| {
        format!(
            "pypi: create {}",
            anodizer_core::path_util::display_path(&out_path)
        )
    })?;
    let mut zip = zip::ZipWriter::new(file);
    let mut base = zip::write::SimpleFileOptions::default()
        .system(zip::System::Unix)
        .compression_method(zip::CompressionMethod::Deflated);
    if let Some(dt) = zip_mtime(mtime) {
        base = base.last_modified_time(dt);
    }
    for (path, contents, mode) in entries {
        zip.start_file(path, base.unix_permissions(mode))
            .with_context(|| format!("pypi: start wheel entry {path}"))?;
        zip.write_all(contents)
            .with_context(|| format!("pypi: write wheel entry {path}"))?;
    }
    zip.finish().context("pypi: finalize wheel zip")?;
    Ok(out_path)
}
