// Build target mapping: triple -> (OS, arch) for archive naming.
//
// This is the canonical mapping used by all stages.  The values returned here
// must match what publish stages (AUR, Homebrew, Krew, winget, etc.) expect
// so that `infer_os`/`infer_arch` in `stage-publish` are a strict subset of
// what this function handles.

/// Default build-target matrix used when neither a build's `targets:` nor
/// `defaults.targets` is configured. Single source of truth shared by the
/// build stage's job planner and preflight's target derivation.
pub const DEFAULT_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-linux-gnu",
];

/// ` target <triple>` for a message naming the target an artifact is built
/// for, or nothing for an artifact with no target, so a message never
/// prints `Some("…")` or a quoted triple.
pub fn target_clause(target: Option<&str>) -> String {
    target.map(|t| format!(" target {t}")).unwrap_or_default()
}

/// ` ids [a, b]` for an entry's `ids:` filter, or nothing when it has none,
/// so a message reads `skipped msi for crate 'app' — filter ids [cli]
/// matched no binaries` and never `Some(["cli"])`.
pub fn ids_clause(ids: Option<&[String]>) -> String {
    ids.map(|ids| format!(" ids {}", crate::text::bracketed(ids)))
        .unwrap_or_default()
}

/// The one Rust-arch-token → anodizer-arch-vocabulary table: Go arch names,
/// except the mips family, which keeps the Rust spellings (`mipsel` /
/// `mips64el`, never Go's `mipsle` / `mips64le`). The mips exception exists
/// because anodizer derives asset names from Rust target triples — the Rust
/// spelling is the vocabulary every asset name, package arch table, and
/// template var already carries.
///
/// Accepts both vocabularies that carry a Rust architecture token: target
/// triple first components (`powerpc64le`, `mips64el`, `riscv64gc`, …), which
/// spell endianness explicitly, and `std::env::consts::ARCH` values
/// (`powerpc64`, `mips64`, …), which do NOT — Rust's `target_arch` is the same
/// string for both endiannesses. `little_endian` disambiguates those
/// endian-ambiguous tokens: pass `cfg!(target_endian = "little")` when mapping
/// the host's own `ARCH`, and `false` when mapping a triple component (a
/// little-endian triple always spells it in the token itself).
///
/// Docker/OCI `platform.architecture` values are GOARCH values, so this single
/// table serves template `Goarch` vars, triple-derived asset naming, and
/// container platform selection — the three consumers whose former private
/// copies disagreed on `powerpc64` and `loongarch64`.
///
/// 32-bit ARM tokens (`arm`, `armv6`, `armv7`, …) are deliberately absent:
/// GOARCH for all of them is plain `"arm"`, while [`map_target`] needs the
/// composite `armv6`/`armv7` archive-naming tokens — the one place the two
/// vocabularies genuinely differ, so each caller keeps its own ARM handling.
///
/// Returns `None` for tokens with no known Go arch name (a typo, a
/// user-supplied prebuilt token) so callers choose their own fallthrough.
pub fn rust_arch_to_goarch(token: &str, little_endian: bool) -> Option<&'static str> {
    let mapped = match token {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        "x86" | "i686" | "i386" | "i586" => "386",
        "s390x" => "s390x",
        "riscv64" | "riscv64gc" => "riscv64",
        "loongarch64" | "loong64" => "loong64",
        "sparcv9" | "sparc64" => "sparc64",
        "powerpc" | "ppc" => "ppc",
        "powerpc64le" | "ppc64le" => "ppc64le",
        "powerpc64" | "ppc64" => {
            if little_endian {
                "ppc64le"
            } else {
                "ppc64"
            }
        }
        "wasm32" | "wasm" => "wasm",
        "mipsel" => "mipsel",
        "mips64el" => "mips64el",
        "mips" => {
            if little_endian {
                "mipsel"
            } else {
                "mips"
            }
        }
        "mips64" => {
            if little_endian {
                "mips64el"
            } else {
                "mips64"
            }
        }
        _ => return None,
    };
    Some(mapped)
}

pub fn map_target(triple: &str) -> (String, String) {
    // OS (substring match)
    // Note: android triples contain "linux" (e.g. aarch64-linux-android),
    // so check android before linux.
    let os = if triple.contains("android") {
        "android"
    } else if triple.contains("ios") {
        "ios"
    } else if triple.contains("linux") {
        "linux"
    } else if triple.contains("darwin") || triple.contains("apple") {
        "darwin"
    } else if triple.contains("windows") {
        "windows"
    } else if triple.contains("freebsd") {
        "freebsd"
    } else if triple.contains("netbsd") {
        "netbsd"
    } else if triple.contains("openbsd") {
        "openbsd"
    } else if triple.contains("aix") {
        "aix"
    } else if triple.contains("solaris") {
        "solaris"
    } else if triple.contains("illumos") {
        "illumos"
    } else {
        "unknown"
    };

    // Architecture
    // First check contains-based patterns (matches util.rs infer_arch behaviour),
    // then fall back to exact first-component matching for Rust-specific arch names.
    //
    // Special case: synthetic "darwin-universal" triple registered for lipo'd
    // macOS universal binaries. There's no real CPU here — emit "all" so
    // publishers (krew especially) can fan it out to amd64+arm64 entries via
    // their `arch == "all"` handling, and so archive naming produces
    // `<name>-darwin-all.<ext>` instead of `<name>-darwin-darwin.<ext>`.
    let arch = if triple == "darwin-universal" {
        "all"
    } else if triple.contains("x86_64") || triple.contains("amd64") {
        "amd64"
    } else if triple.contains("aarch64") || triple.contains("arm64") {
        "arm64"
    } else {
        let first = triple.split('-').next().unwrap_or("unknown");
        match first {
            // Archive naming carries the composite armv6/armv7 token (GOARCH
            // would be plain "arm"), so 32-bit ARM stays outside the shared
            // goarch table.
            "armv7" | "armv7l" => "armv7",
            "armv6" | "armv6l" | "arm" => "armv6",
            // Triple components spell endianness explicitly (mips64el,
            // powerpc64le), so the endian-ambiguous-host disambiguation is off.
            other => rust_arch_to_goarch(other, false).unwrap_or(other),
        }
    };

    (os.to_string(), arch.to_string())
}

/// Map a target triple to its libc family for the `{{ .Libc }}` template var.
///
/// Returns the triple's libc-environment component using the same spelling
/// the codebase already uses for triples (`musl` for `*-musl`, `gnu` for
/// `*-gnu*`). Targets with no libc concept (macOS, Windows, bare-metal)
/// return an empty string so `conflicts`/`provides` templates that branch on
/// `{{ .Libc }}` degrade cleanly to the non-libc value.
pub fn libc_from_target(triple: &str) -> &'static str {
    if triple.contains("musl") {
        "musl"
    } else if triple.contains("gnu") {
        "gnu"
    } else {
        ""
    }
}

/// The ABI component of a target triple, for the `{{ .Abi }}` template var.
///
/// The fourth dash-separated component (`gnu`, `musl`, `gnueabihf`, `msvc`,
/// `gnullvm`, …) with any glibc version suffix (`gnu.2.17`) dropped. A triple
/// of three components or fewer (`aarch64-apple-darwin`,
/// `aarch64-linux-android`, `wasm32-unknown-unknown`) names no ABI and
/// returns the empty string.
pub fn abi_from_target(triple: &str) -> &str {
    triple
        .split('-')
        .nth(3)
        .and_then(|abi| abi.split('.').next())
        .unwrap_or("")
}

/// A target triple whose architecture has no known Debian (`dpkg`)
/// architecture name.
///
/// Carries the offending input so the caller can build an actionable hard-fail
/// message naming the triple that could not be mapped — never a silent
/// fallthrough to a raw triple fragment that would mis-index the `.deb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDebianArch {
    /// The triple (or arch token) that could not be mapped to a Debian arch.
    pub input: String,
}

impl std::fmt::Display for UnknownDebianArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no Debian (dpkg) architecture name is known for target '{}' \
             — set an explicit `deb_architecture:` override on the Artifactory \
             entry (e.g. `deb_architecture: \"amd64\"`) to name the repository \
             slice for this build",
            self.input
        )
    }
}

impl std::error::Error for UnknownDebianArch {}

/// Map a target triple to its Debian architecture name (the value apt and the
/// Debian repository index use), e.g. `amd64`, `arm64`, `armhf`, `i386`.
///
/// This differs from [`map_target`]'s Go-style arch in the names
/// Debian spells differently: `386` → `i386`, `armv7` → `armhf`,
/// `armv5` → `armel`, `ppc64le` → `ppc64el`. The result is suitable for the
/// `deb.architecture=` Artifactory matrix param so an uploaded `.deb` ends up in
/// the correct architecture slice of the repo index.
///
/// *Fallible by design*: an architecture with no known Debian spelling returns
/// [`UnknownDebianArch`] rather than relabeling it with a raw triple fragment.
/// A user-supplied `prebuilt` target can carry an arbitrary arch token, and a
/// silent wrong `deb.architecture=` value would mis-index the `.deb` into the
/// wrong (or an empty-named) repository slice — exactly the silent-wrong-value
/// failure this stage exists to prevent. Mirrors the fallible pattern of
/// `aur_arch::triple_to_pacman_arch`.
pub fn debian_arch_from_target(triple: &str) -> Result<String, UnknownDebianArch> {
    let (_, arch) = map_target(triple);
    debian_arch_from_arch(&arch)
        .map(str::to_string)
        .ok_or_else(|| UnknownDebianArch {
            input: triple.to_string(),
        })
}

/// Map a Go-style arch name (as produced by [`map_target`]) to its
/// Debian architecture spelling, or `None` when the arch has no known Debian
/// equivalent.
///
/// Split out from [`debian_arch_from_target`] so callers that already hold the
/// `(os, arch)` pair don't re-parse the triple. The recognized set is the
/// Debian `dpkg` architecture names anodizer can build for: every arch
/// [`map_target`] produces for a Linux target is enumerated here; anything else
/// (a `darwin-universal` synthetic, an unmapped `prebuilt` token, a typo)
/// returns `None` so the caller hard-fails instead of shipping a wrong slice.
///
/// Every row of nfpm v2's `archToDebian` resolves through here, under both
/// nfpm's `armN` keys and anodizer's `armvN` aliases, so a deb filename and a
/// deb-layout upload can never name one package with two architectures. ARMv6
/// is `armhf`, as nfpm maps it: the hard-float userland is what a Raspbian-era
/// ARMv6 build actually ships.
pub fn debian_arch_from_arch(arch: &str) -> Option<&'static str> {
    let mapped = match arch {
        "amd64" | "x86_64" => "amd64",
        "arm64" | "aarch64" => "arm64",
        "386" => "i386",
        "arm7" | "armv7" => "armhf",
        "arm6" | "armv6" => "armhf",
        "arm5" | "armv5" => "armel",
        "mips64le" => "mips64el",
        "mipsle" => "mipsel",
        "s390" => "s390x",
        "ppc64le" => "ppc64el",
        "ppc64" => "ppc64",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        "mips64" => "mips64",
        "mips64el" => "mips64el",
        "mips" => "mips",
        "mipsel" => "mipsel",
        "sparc64" => "sparc64",
        "loong64" => "loong64",
        _ => return None,
    };
    Some(mapped)
}

/// Returns `true` if the target triple represents any Apple/Darwin-kernel
/// target — macOS **and** iOS/tvOS/watchOS (all `*-apple-*`). Broad by design:
/// use [`is_macos`] when a consumer accepts only real macOS (e.g. a Homebrew
/// formula), since iOS/tvOS/watchOS archives cannot be `brew install`ed.
pub fn is_darwin(triple: &str) -> bool {
    triple.contains("darwin") || triple.contains("apple")
}

/// Returns `true` only for a genuine macOS target (`*-apple-darwin`, plus the
/// synthetic `darwin-universal`) — NOT iOS/tvOS/watchOS, which are `*-apple-*`
/// but carry a different platform suffix. This is the eligibility predicate for
/// macOS-install channels: unlike [`is_darwin`]'s broad `apple` match, it
/// excludes `aarch64-apple-ios`/`-tvos`/`-watchos` so a non-installable Apple
/// archive never becomes a formula/cask `url`.
pub fn is_macos(triple: &str) -> bool {
    triple.contains("darwin")
}

/// Returns `true` if the target triple represents a Linux target.
///
/// Excludes Android, which also contains "linux" in the triple.
pub fn is_linux(triple: &str) -> bool {
    triple.contains("linux") && !triple.contains("android")
}

/// Returns `true` if the target triple represents a Windows target.
pub fn is_windows(triple: &str) -> bool {
    triple.contains("windows")
}

/// Returns `true` if the target triple is a Windows-MSVC target
/// (e.g. `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`).
///
/// MSVC targets are distinguished from `*-windows-gnu` because they cannot
/// be cross-compiled off a Windows host: they need the MSVC SDK / CRT
/// headers (e.g. `assert.h`) that cargo-zigbuild does not bundle, whereas
/// `*-windows-gnu` links against the MinGW runtime zig ships and builds
/// from any host.
pub fn is_windows_msvc(triple: &str) -> bool {
    triple.contains("windows-msvc")
}

/// Returns `true` if the target triple represents an iOS target.
pub fn is_ios(triple: &str) -> bool {
    triple.contains("ios")
}

/// Returns `true` if the target triple represents an AIX target.
pub fn is_aix(triple: &str) -> bool {
    triple.contains("aix")
}

/// Returns `true` if the target triple is eligible for nfpm packaging.
///
/// nfpm filters artifacts by
/// `ByGooses("linux", "ios", "android", "aix")`.
pub fn is_nfpm_target(triple: &str) -> bool {
    is_linux(triple) || is_ios(triple) || triple.contains("android") || is_aix(triple)
}

/// Map an optional target triple to `(os, arch)` strings, falling back to
/// `(default_os, "amd64")` when no triple is supplied.
///
/// Each platform-specific stage (DMG, AppBundle, NSIS, Flatpak) needs the
/// same lookup but with its own platform-specific default OS — DMG and
/// AppBundle default to darwin, NSIS to windows, Flatpak to linux. Sharing
/// the call site here keeps the default-OS list discoverable in one place.
pub fn os_arch_with_default(target: Option<&str>, default_os: &str) -> (String, String) {
    target
        .map(map_target)
        .unwrap_or_else(|| (default_os.to_string(), "amd64".to_string()))
}

#[cfg(test)]
pub(crate) mod tests {

    #[test]
    fn a_target_clause_names_the_triple_or_nothing() {
        assert_eq!(
            target_clause(Some("x86_64-unknown-linux-gnu")),
            " target x86_64-unknown-linux-gnu"
        );
        assert_eq!(target_clause(None), "");
    }

    #[test]
    fn an_ids_clause_names_the_list_or_nothing() {
        let ids = vec!["app".to_string(), "cli".to_string()];
        assert_eq!(super::ids_clause(Some(&ids)), " ids [app, cli]");
        assert_eq!(super::ids_clause(None), "");
    }

    /// No production message prints a target, an `ids:` list or an
    /// `Option` with `{:?}`, which renders `Some("x86_64-unknown-linux-gnu")`
    /// or `["app"]`; a target goes through `target_clause`, an `ids:` list
    /// through `ids_clause`. Read two ways: the literal's own words
    /// (`target {:?}`), and the argument each Debug placeholder takes, whatever
    /// the words around it.
    #[test]
    fn no_production_message_prints_a_target_with_debug_formatting() {
        use crate::test_helpers::test_sources::{cached_regex, literal_spans, production_corpus};
        let debug_target = cached_regex(
            r"target[ =:]+\{[a-z_.]*:\?\}|\{(target|[a-z_]+\.target):\?\}".to_string(),
        );
        let mut offenders = Vec::new();
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            for span in literal_spans(&source.text) {
                let literal = &source.text[span];
                if debug_target.is_match(literal) {
                    offenders.push(format!("{path}: {literal}"));
                }
            }
            for body in &source.bodies {
                for arg in debug_printed_targets(body) {
                    offenders.push(format!("{path}: {arg}"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "print a target through target_clause, an ids list through ids_clause, \
             and an Option by its value: {offenders:#?}"
        );
    }

    /// The arguments of `body`'s format strings that a Debug placeholder
    /// (`{:?}`, `{name:?}`, `{0:#?}`) prints and that name a target or an
    /// `ids:` list (a path ending in `target`, `ids`, `*_target` or `*_ids`,
    /// method calls after it left out) or a binding the body types
    /// `Option<…>`.
    fn debug_printed_targets(body: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{cached_regex, literal_spans};
        let spans = literal_spans(body);
        let mut found = Vec::new();
        for span in &spans {
            let literal = &body[span.clone()];
            if !literal.contains('?') {
                continue;
            }
            let args = macro_args_after(body, span.end, &spans);
            for expr in debug_placeholder_args(literal, &args) {
                let e = expr.trim().trim_start_matches(['&', '*']).trim();
                let path = cached_regex(r"^[A-Za-z_]\w*(\.[A-Za-z_]\w*)*".to_string());
                let Some(m) = path.find(e) else { continue };
                let mut segments: Vec<&str> = m.as_str().split('.').collect();
                if e[m.end()..].starts_with('(') && segments.len() > 1 {
                    segments.pop();
                }
                let last = *segments.last().unwrap_or(&"");
                let named = last == "target"
                    || last == "ids"
                    || last.ends_with("_target")
                    || last.ends_with("_ids");
                let optional = segments.len() == 1
                    && cached_regex(format!(r"\b{last}\s*:\s*&?\s*(mut\s+)?Option\s*<"))
                        .is_match(body);
                if named || optional {
                    found.push(expr.trim().to_string());
                }
            }
        }
        found
    }

    /// The comma-separated arguments that follow a format string ending at
    /// `end`, up to the bracket that closes the call; empty when the literal
    /// is not followed by a comma.
    pub(crate) fn macro_args_after(
        body: &str,
        end: usize,
        spans: &[std::ops::Range<usize>],
    ) -> Vec<String> {
        let rest = &body[end..];
        let Some(comma) = rest.find(|c: char| !c.is_whitespace()) else {
            return Vec::new();
        };
        if !rest[comma..].starts_with(',') {
            return Vec::new();
        }
        let start = end + comma + 1;
        let mut args = Vec::new();
        let mut depth = 0i32;
        let mut current = String::new();
        let mut i = start;
        while i < body.len() {
            if let Some(span) = spans.iter().find(|s| s.start == i) {
                current.push_str(&body[span.clone()]);
                i = span.end;
                continue;
            }
            let c = body[i..].chars().next().unwrap_or(' ');
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => break,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    args.push(std::mem::take(&mut current));
                    i += 1;
                    continue;
                }
                _ => {}
            }
            current.push(c);
            i += c.len_utf8();
        }
        if !current.trim().is_empty() {
            args.push(current);
        }
        args
    }

    /// The expression each Debug placeholder of `literal` prints: the next
    /// positional argument, the indexed one, a `name = expr` argument, or
    /// the captured name itself.
    fn debug_placeholder_args(literal: &str, args: &[String]) -> Vec<String> {
        placeholder_args(literal, args)
            .into_iter()
            .filter(|(spec, _)| spec.ends_with('?'))
            .map(|(_, arg)| arg)
            .collect()
    }

    /// Each placeholder of `literal` with its format spec (the text after
    /// `:`, empty for Display) and the expression it prints: the next
    /// positional argument, an indexed one, a `name = value` argument, or
    /// the captured name itself.
    pub(crate) fn placeholder_args(literal: &str, args: &[String]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut next = 0usize;
        let chars: Vec<char> = literal.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '{' && chars.get(i + 1) == Some(&'{') {
                i += 2;
                continue;
            }
            if chars[i] != '{' {
                i += 1;
                continue;
            }
            let Some(close) = chars[i..].iter().position(|&c| c == '}') else {
                break;
            };
            let inner: String = chars[i + 1..i + close].iter().collect();
            i += close + 1;
            let (name, spec) = inner.split_once(':').unwrap_or((inner.as_str(), ""));
            let name = name.trim();
            let arg = if name.is_empty() {
                next += 1;
                args.get(next - 1).cloned()
            } else if let Ok(index) = name.parse::<usize>() {
                args.get(index).cloned()
            } else {
                Some(
                    args.iter()
                        .find_map(|a| {
                            let (key, value) = a.split_once('=')?;
                            (key.trim() == name && !value.starts_with('='))
                                .then(|| value.to_string())
                        })
                        .unwrap_or_else(|| name.to_string()),
                )
            };
            if let Some(arg) = arg {
                out.push((spec.to_string(), arg));
            }
        }
        out
    }

    #[test]
    fn a_debug_print_of_a_target_ids_or_option_argument_is_found_whatever_the_words() {
        let reported = [
            (
                "fn f() { log.warn(&format!(\"skipped {:?}\", cfg.ids)); }",
                "cfg.ids",
            ),
            (
                "fn f() { bail!(\"no match for {:?}\", d.target.as_deref()); }",
                "d.target.as_deref()",
            ),
            (
                "fn f() { format!(\"{} built {:?}\", name, build_target); }",
                "build_target",
            ),
            (
                "fn f() { format!(\"{x:?} matched\", x = sign.ids); }",
                "sign.ids",
            ),
            (
                "fn f() { format!(\"{1:?} and {0}\", a, job_ids); }",
                "job_ids",
            ),
            ("fn f() { format!(\"filter {ids:?}\"); }", "ids"),
            (
                "fn f(prev: Option<String>) { format!(\"previous {:?}\", prev); }",
                "prev",
            ),
            (
                "fn f() { let tag: Option<&str> = None; format!(\"tag {tag:#?}\"); }",
                "tag",
            ),
            (
                "fn f() { format!(\"{:?}\", ids.unwrap_or(&[])); }",
                "ids.unwrap_or(&[])",
            ),
        ];
        for (body, expected) in reported {
            assert_eq!(
                debug_printed_targets(body),
                vec![expected.to_string()],
                "{body}"
            );
        }
        let clean = [
            "fn f() { format!(\"skipped{}\", ids_clause(cfg.ids.as_deref())); }",
            "fn f() { format!(\"{}\", target_clause(d.target.as_deref())); }",
            "fn f() { format!(\"raw {:?}\", template); }",
            "fn f(name: String) { format!(\"name {name:?}\"); }",
            "fn f() { format!(\"{:?} then {}\", path, cfg.ids.len()); }",
            "fn f() { format!(\"{{ids:?}} {}\", cfg.ids_count); }",
            "fn f() { format!(\"x\", target); }",
        ];
        for body in clean {
            assert!(
                debug_printed_targets(body).is_empty(),
                "{body}: {:?}",
                debug_printed_targets(body)
            );
        }
    }
    use super::*;

    #[test]
    fn the_architecture_names_documented_are_what_map_target_produces() {
        let page = crate::test_helpers::docs_pages::read_docs_page("general/templates.md");
        let section = page
            .split("### Architecture names")
            .nth(1)
            .and_then(|rest| rest.split("\n### ").next())
            .expect("templates.md has an Architecture names section");
        let rows: Vec<(&str, &str)> = section
            .lines()
            .filter_map(|line| {
                let cells: Vec<&str> = line.split('|').map(str::trim).collect();
                match cells.as_slice() {
                    ["", target, arch, ""] if target.starts_with('`') && arch.starts_with('`') => {
                        Some((target.trim_matches('`'), arch.trim_matches('`')))
                    }
                    _ => None,
                }
            })
            .collect();
        assert_eq!(rows.len(), 19, "documented rows: {rows:?}");
        for (target, arch) in rows {
            assert_eq!(map_target(target).1, arch, "{target}");
        }
    }

    #[test]
    fn test_target_to_os_arch() {
        let (os, arch) = map_target("x86_64-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "amd64");
    }

    #[test]
    fn test_darwin_arm64() {
        let (os, arch) = map_target("aarch64-apple-darwin");
        assert_eq!(os, "darwin");
        assert_eq!(arch, "arm64");
    }

    #[test]
    fn test_windows() {
        let (os, arch) = map_target("x86_64-pc-windows-msvc");
        assert_eq!(os, "windows");
        assert_eq!(arch, "amd64");
    }

    #[test]
    fn test_is_macos_excludes_apple_non_macos() {
        // Genuine macOS (and the synthetic universal) are macOS...
        assert!(is_macos("x86_64-apple-darwin"));
        assert!(is_macos("aarch64-apple-darwin"));
        assert!(is_macos("darwin-universal"));
        // ...but iOS/tvOS/watchOS are `is_darwin` (broad apple) yet NOT `is_macos`.
        for t in [
            "aarch64-apple-ios",
            "aarch64-apple-tvos",
            "aarch64-apple-watchos",
        ] {
            assert!(is_darwin(t), "{t} is a broad apple/darwin target");
            assert!(
                !is_macos(t),
                "{t} must NOT be macOS — no brew-installable binary"
            );
        }
        assert!(!is_macos("x86_64-unknown-linux-gnu"));
        assert!(!is_macos("x86_64-pc-windows-msvc"));
    }

    #[test]
    fn test_is_windows_msvc() {
        assert!(is_windows_msvc("x86_64-pc-windows-msvc"));
        assert!(is_windows_msvc("aarch64-pc-windows-msvc"));
        assert!(!is_windows_msvc("x86_64-pc-windows-gnu"));
        assert!(!is_windows_msvc("x86_64-unknown-linux-gnu"));
        assert!(!is_windows_msvc("aarch64-apple-darwin"));
    }

    #[test]
    fn test_riscv64() {
        let (os, arch) = map_target("riscv64gc-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "riscv64");
    }

    #[test]
    fn test_i686() {
        let (os, arch) = map_target("i686-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "386");
    }

    #[test]
    fn test_armv7() {
        let (os, arch) = map_target("armv7-unknown-linux-gnueabihf");
        assert_eq!(os, "linux");
        assert_eq!(arch, "armv7");
    }

    #[test]
    fn test_freebsd() {
        let (os, arch) = map_target("x86_64-unknown-freebsd");
        assert_eq!(os, "freebsd");
        assert_eq!(arch, "amd64");
    }

    #[test]
    fn test_s390x() {
        let (os, arch) = map_target("s390x-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "s390x");
    }

    #[test]
    fn test_ppc64le() {
        let (os, arch) = map_target("powerpc64le-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "ppc64le");
    }

    #[test]
    fn test_android() {
        let (os, arch) = map_target("aarch64-linux-android");
        assert_eq!(os, "android");
        assert_eq!(arch, "arm64");
    }

    #[test]
    fn test_linux_musl() {
        let (os, arch) = map_target("aarch64-unknown-linux-musl");
        assert_eq!(os, "linux");
        assert_eq!(arch, "arm64");
    }

    #[test]
    fn test_unknown_target() {
        let (os, arch) = map_target("frob-unknown-unknown");
        assert_eq!(os, "unknown");
        assert_eq!(arch, "frob");
    }

    /// 32-bit PowerPC and WebAssembly have canonical Go arch names, so they
    /// stop reaching arch-keyed outputs (archive names, checksums, nfpm,
    /// krew, docker, release asset matching) as their raw Rust tokens.
    #[test]
    fn rust_arch_to_goarch_maps_powerpc_and_wasm32() {
        assert_eq!(rust_arch_to_goarch("powerpc", false), Some("ppc"));
        assert_eq!(rust_arch_to_goarch("wasm32", false), Some("wasm"));
        assert_eq!(map_target("wasm32-unknown-unknown").1, "wasm");
        assert_eq!(map_target("powerpc-unknown-linux-gnu").1, "ppc");
    }

    #[test]
    fn test_ios() {
        let (os, arch) = map_target("aarch64-apple-ios");
        assert_eq!(os, "ios");
        assert_eq!(arch, "arm64");
    }

    #[test]
    fn test_aix() {
        let (os, arch) = map_target("powerpc64-ibm-aix");
        assert_eq!(os, "aix");
        assert_eq!(arch, "ppc64");
    }

    #[test]
    fn test_solaris_sparcv9() {
        let (os, arch) = map_target("sparcv9-sun-solaris");
        assert_eq!(os, "solaris");
        assert_eq!(arch, "sparc64");
    }

    #[test]
    fn test_sparc64_linux() {
        let (os, arch) = map_target("sparc64-unknown-linux-gnu");
        assert_eq!(os, "linux");
        assert_eq!(arch, "sparc64");
    }

    #[test]
    fn test_illumos() {
        let (os, arch) = map_target("x86_64-unknown-illumos");
        assert_eq!(os, "illumos");
        assert_eq!(arch, "amd64");
    }

    /// Every non-ARM token the shared goarch table covers must agree with
    /// `map_target`'s triple-derived arch — the agreement that formerly held
    /// only by parallel-maintained match tables (and had already broken on
    /// powerpc64 / loongarch64 between the private copies).
    #[test]
    fn test_goarch_table_agrees_with_map_target_on_every_token() {
        let tokens = [
            "x86_64",
            "amd64",
            "aarch64",
            "arm64",
            "i686",
            "i386",
            "i586",
            "s390x",
            "riscv64",
            "riscv64gc",
            "loongarch64",
            "loong64",
            "sparcv9",
            "sparc64",
            "powerpc64",
            "ppc64",
            "powerpc64le",
            "ppc64le",
            "mips",
            "mipsel",
            "mips64",
            "mips64el",
        ];
        for token in tokens {
            let expected = rust_arch_to_goarch(token, false)
                .unwrap_or_else(|| panic!("table must cover {token}"));
            let (_, arch) = map_target(&format!("{token}-unknown-linux-gnu"));
            assert_eq!(
                arch, expected,
                "map_target and rust_arch_to_goarch must agree on '{token}'"
            );
        }
    }

    #[test]
    fn test_goarch_endian_disambiguation() {
        // Rust's env ARCH is "powerpc64" / "mips64" for BOTH endiannesses;
        // only the endian flag tells them apart. Go's runtime GOARCH on a
        // little-endian POWER host is ppc64le, never ppc64.
        assert_eq!(rust_arch_to_goarch("powerpc64", true), Some("ppc64le"));
        assert_eq!(rust_arch_to_goarch("powerpc64", false), Some("ppc64"));
        assert_eq!(rust_arch_to_goarch("mips64", true), Some("mips64el"));
        assert_eq!(rust_arch_to_goarch("mips64", false), Some("mips64"));
        assert_eq!(rust_arch_to_goarch("mips", true), Some("mipsel"));
        // Explicitly-little tokens are little regardless of the flag.
        assert_eq!(rust_arch_to_goarch("powerpc64le", false), Some("ppc64le"));
        assert_eq!(rust_arch_to_goarch("mips64el", false), Some("mips64el"));
    }

    #[test]
    fn test_goarch_table_excludes_arm_and_unknowns() {
        // 32-bit ARM is the deliberate vocabulary split: GOARCH is "arm" while
        // map_target needs armv6/armv7 — each caller keeps its own handling.
        assert_eq!(rust_arch_to_goarch("arm", true), None);
        assert_eq!(rust_arch_to_goarch("armv7", false), None);
        assert_eq!(rust_arch_to_goarch("frob", false), None);
    }

    #[test]
    fn abi_is_the_fourth_triple_component_without_a_glibc_version() {
        assert_eq!(abi_from_target("x86_64-unknown-linux-gnu"), "gnu");
        assert_eq!(abi_from_target("x86_64-unknown-linux-musl"), "musl");
        assert_eq!(abi_from_target("x86_64-pc-windows-msvc"), "msvc");
        assert_eq!(abi_from_target("x86_64-pc-windows-gnu"), "gnu");
        assert_eq!(
            abi_from_target("armv7-unknown-linux-gnueabihf"),
            "gnueabihf"
        );
        assert_eq!(abi_from_target("aarch64-unknown-linux-gnu.2.17"), "gnu");
        assert_eq!(abi_from_target("aarch64-linux-android"), "");
        assert_eq!(abi_from_target("aarch64-apple-darwin"), "");
        assert_eq!(abi_from_target("darwin-universal"), "");
        assert_eq!(abi_from_target(""), "");
    }

    #[test]
    fn test_libc_from_target() {
        assert_eq!(libc_from_target("x86_64-unknown-linux-musl"), "musl");
        assert_eq!(libc_from_target("aarch64-unknown-linux-musl"), "musl");
        assert_eq!(libc_from_target("x86_64-unknown-linux-gnu"), "gnu");
        assert_eq!(libc_from_target("armv7-unknown-linux-gnueabihf"), "gnu");
        // No libc concept — empty so templates degrade cleanly.
        assert_eq!(libc_from_target("x86_64-apple-darwin"), "");
        assert_eq!(libc_from_target("x86_64-pc-windows-msvc"), "");
        assert_eq!(libc_from_target("x86_64-pc-windows-gnu"), "gnu");
    }

    #[test]
    fn test_debian_arch_from_target() {
        // Names Debian spells differently from the Go-style arch.
        assert_eq!(
            debian_arch_from_target("x86_64-unknown-linux-gnu").unwrap(),
            "amd64"
        );
        assert_eq!(
            debian_arch_from_target("aarch64-unknown-linux-gnu").unwrap(),
            "arm64"
        );
        assert_eq!(
            debian_arch_from_target("armv7-unknown-linux-gnueabihf").unwrap(),
            "armhf"
        );
        assert_eq!(
            debian_arch_from_target("i686-unknown-linux-gnu").unwrap(),
            "i386"
        );
        // ARMv6 is armhf, the same answer nfpm's archToDebian gives the deb
        // filename, so a package and its repository slice agree.
        assert_eq!(
            debian_arch_from_target("arm-unknown-linux-gnueabi").unwrap(),
            "armhf"
        );
        assert_eq!(
            debian_arch_from_target("powerpc64le-unknown-linux-gnu").unwrap(),
            "ppc64el"
        );
        // Names already matching Debian pass through unchanged.
        assert_eq!(
            debian_arch_from_target("s390x-unknown-linux-gnu").unwrap(),
            "s390x"
        );
        assert_eq!(
            debian_arch_from_target("riscv64gc-unknown-linux-gnu").unwrap(),
            "riscv64"
        );
        assert_eq!(
            debian_arch_from_target("loongarch64-unknown-linux-gnu").unwrap(),
            "loong64"
        );
    }

    #[test]
    fn test_debian_arch_unmapped_triple_hard_errors() {
        // An unmapped / exotic / user-supplied prebuilt triple must HARD-ERROR
        // with the offending triple, never silently relabel a raw fragment as
        // the deb architecture (which would mis-index the .deb).
        // Note: deb-arch derivation is arch-only (map_target ignores the OS
        // for the arch token), and the deb stage only ever feeds Linux deb
        // artifacts here — so these are tokens map_target leaves unmapped
        // (`frob`) or an arch dpkg has no name for (`wasm`, from
        // `wasm32-unknown-unknown`) or the `all` synthetic, none of which is a
        // dpkg architecture.
        for bad in [
            "frob-unknown-linux-gnu",
            "wasm32-unknown-unknown",
            "darwin-universal",
        ] {
            let err = debian_arch_from_target(bad).expect_err(&format!("'{bad}' must be rejected"));
            assert_eq!(err.input, bad, "error carries the offending triple");
            let msg = err.to_string();
            assert!(msg.contains(bad), "message quotes the bad triple: {msg}");
            assert!(
                msg.contains("deb_architecture"),
                "message names the override field as the fix: {msg}"
            );
        }
    }

    #[test]
    fn test_is_nfpm_target() {
        assert!(is_nfpm_target("x86_64-unknown-linux-gnu"));
        assert!(is_nfpm_target("aarch64-linux-android"));
        assert!(is_nfpm_target("aarch64-apple-ios"));
        assert!(is_nfpm_target("powerpc64-ibm-aix"));
        assert!(!is_nfpm_target("x86_64-apple-darwin"));
        assert!(!is_nfpm_target("x86_64-pc-windows-msvc"));
        assert!(!is_nfpm_target("x86_64-unknown-freebsd"));
    }
}
