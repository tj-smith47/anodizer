use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::{HumanDuration, StringOrBool, deserialize_string_or_bool_opt};

// UpxConfig

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct UpxConfig {
    /// Unique identifier for this UPX config.
    pub id: Option<String>,
    /// Build IDs filter: only compress binaries from builds whose `id` is in this list.
    pub ids: Option<Vec<String>>,
    /// Whether to compress binaries with UPX.
    /// Accepts a bool or a template string that evaluates to a bool.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub enabled: Option<StringOrBool>,
    /// UPX executable path or name (default: "upx").
    pub binary: String,
    /// Extra arguments passed to UPX after every other flag (e.g., `["--force-macos"]`).
    pub args: Vec<String>,
    /// When true, fail the build if UPX is not found.
    pub required: bool,
    /// Target triples to compress binaries for (empty means all targets).
    pub targets: Option<Vec<String>>,
    /// UPX compression level string (e.g., "1"-"9", "best"). Maps to `--compress` flag.
    pub compress: Option<String>,
    /// Use LZMA compression (--lzma flag).
    pub lzma: Option<bool>,
    /// Use brute-force compression (`--brute` flag), which tries every method
    /// and filter. On a 50 MB binary `--best --lzma` takes 37.7 s and
    /// `--brute` was still running after 1000 s; a cfgd nightly ran it until
    /// its job's 60-minute `timeout-minutes` killed it. A step that holds the CPU that long
    /// on a hosted runner can trip GitHub's abuse detection and get the
    /// account's Actions disabled. Use `compress: best` with `lzma: true`
    /// instead. `--brute` or `--ultra-brute` written in `args` is the same
    /// setting. `check config` warns on an entry the release runs with
    /// either, and `--strict` refuses it unless the entry sets `timeout`.
    pub brute: Option<bool>,
    /// The longest one UPX run may take, as a duration (`"10m"`, `"90s"`). A
    /// run still going at the limit is killed with its whole process tree and
    /// the stage fails naming this key. Default: `10m`, about 16 times what
    /// `--best --lzma` takes on a 50 MB binary and well under a hosted
    /// runner's job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
}

impl UpxConfig {
    /// The limit one UPX run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// The UPX flag that makes this entry try every method and filter, and
    /// the setting it comes from: `brute: true` passes `--brute`, and an
    /// `args` item that is exactly `--brute` or `--ultra-brute` before any
    /// `--` passes that flag. UPX takes only those two exact spellings
    /// (no abbreviation, no `=value`, case-sensitive), and reads an item
    /// after `--` as a file name.
    pub fn brute_flag(&self) -> Option<(String, &'static str)> {
        if self.brute == Some(true) {
            return Some(("brute: true".to_string(), "--brute"));
        }
        self.args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .find_map(|arg| match arg.as_str() {
                "--brute" => Some("--brute"),
                "--ultra-brute" => Some("--ultra-brute"),
                _ => None,
            })
            .map(|flag| (format!("args {flag}"), flag))
    }

    /// How a check that runs before the release reads this entry's
    /// `enabled`: `None` when the release never runs it (unset or false),
    /// `Some("")` when it always does, and `Some("if enabled, ")` when a
    /// template decides at release time.
    pub fn release_runs_clause(&self) -> Option<&'static str> {
        match self.enabled.as_ref()? {
            flag if flag.is_template() => Some("if enabled, "),
            flag => flag.as_bool().then_some(""),
        }
    }

    /// The `check config` warning for an entry the release runs with brute
    /// compression, named by its place in the `upx:` list.
    pub fn brute_warning(&self, index: usize) -> Option<String> {
        let clause = self.release_runs_clause()?;
        let (source, flag) = self.brute_flag()?;
        Some(format!(
            "upx[{index}]: {clause}{source} runs upx {flag}; upx --brute was still running after \
             1000 s on a 50 MB binary that compress: best with lzma: true packs in 37.7 s, and \
             a step that holds the CPU until the job's time limit can get the account's GitHub \
             Actions disabled, so use compress: best and lzma: true"
        ))
    }

    /// The refusal `--strict` gives an entry the release runs with brute
    /// compression and whose `timeout` is left to its default.
    pub fn brute_strict_refusal(&self, index: usize) -> Option<String> {
        if self.timeout.is_some() {
            return None;
        }
        let clause = self.release_runs_clause()?;
        let (source, _) = self.brute_flag()?;
        Some(format!(
            "upx[{index}]: {clause}{source} needs an explicit upx[{index}].timeout under \
             --strict, since a step that holds the CPU until the job's time limit can get the \
             account's GitHub Actions disabled"
        ))
    }

    /// The refusal a strict release gives an entry it is about to run: the
    /// stage has already read `enabled`, so the message carries no
    /// "if enabled" clause.
    pub fn brute_strict_refusal_at_run(&self, index: usize) -> Option<String> {
        Self {
            enabled: Some(StringOrBool::Bool(true)),
            ..self.clone()
        }
        .brute_strict_refusal(index)
    }
}

impl Default for UpxConfig {
    fn default() -> Self {
        UpxConfig {
            id: None,
            ids: None,
            enabled: None,
            binary: "upx".to_string(),
            args: Vec::new(),
            required: false,
            targets: None,
            compress: None,
            lzma: None,
            brute: None,
            timeout: None,
        }
    }
}

/// Custom deserializer for the `upx` field.
/// Accepts:
///   - null/missing → empty vec (via serde default)
///   - a single object → vec of one UpxConfig
///   - an array → vec of UpxConfig
pub(super) fn deserialize_upx<'de, D>(deserializer: D) -> Result<Vec<UpxConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::{self, Visitor};

    struct UpxVisitor;

    impl<'de> Visitor<'de> for UpxVisitor {
        type Value = Vec<UpxConfig>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a UPX config object or an array of UPX config objects")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut configs = Vec::new();
            while let Some(item) = seq.next_element::<UpxConfig>()? {
                configs.push(item);
            }
            Ok(configs)
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            let config = UpxConfig::deserialize(de::value::MapAccessDeserializer::new(map))?;
            Ok(vec![config])
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
    }

    deserializer.deserialize_any(UpxVisitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    // `upx:` uses the hand-written `deserialize_upx` (single-object OR array OR
    // null → Vec<UpxConfig>). Each visitor arm is driven through a wrapper
    // struct that mirrors the real field attributes.
    #[derive(Deserialize)]
    struct UpxWrapper {
        #[serde(default, deserialize_with = "deserialize_upx")]
        upx: Vec<UpxConfig>,
    }

    #[test]
    fn default_fills_upx_binary_and_empty_lists() {
        let d = UpxConfig::default();
        assert_eq!(d.binary, "upx");
        assert!(d.args.is_empty());
        assert!(!d.required);
        assert!(d.id.is_none());
        assert!(d.ids.is_none());
        assert!(d.enabled.is_none());
        assert!(d.targets.is_none());
        assert!(d.compress.is_none());
        assert!(d.lzma.is_none());
        assert!(d.brute.is_none());
    }

    #[test]
    fn single_object_becomes_one_element_vec() {
        let w: UpxWrapper = serde_yaml_ng::from_str("upx:\n  compress: best\n").unwrap();
        assert_eq!(w.upx.len(), 1);
        assert_eq!(w.upx[0].compress.as_deref(), Some("best"));
        // Fields omitted from YAML still take their struct defaults.
        assert_eq!(w.upx[0].binary, "upx");
    }

    #[test]
    fn array_collects_every_entry() {
        let w: UpxWrapper =
            serde_yaml_ng::from_str("upx:\n  - id: a\n  - id: b\n  - id: c\n").unwrap();
        assert_eq!(w.upx.len(), 3);
        assert_eq!(w.upx[0].id.as_deref(), Some("a"));
        assert_eq!(w.upx[2].id.as_deref(), Some("c"));
    }

    #[test]
    fn null_and_missing_yield_empty_vec() {
        let null: UpxWrapper = serde_yaml_ng::from_str("upx: null").unwrap();
        assert!(null.upx.is_empty());
        let missing: UpxWrapper = serde_yaml_ng::from_str("{}").unwrap();
        assert!(missing.upx.is_empty());
    }

    #[test]
    fn unknown_field_is_rejected() {
        // `deny_unknown_fields` on UpxConfig must reject typos rather than
        // silently drop them into a no-op.
        let r: Result<UpxWrapper, _> = serde_yaml_ng::from_str("upx:\n  compres: best\n");
        assert!(r.is_err(), "unknown field `compres` must be rejected");
    }

    #[test]
    fn enabled_accepts_bool_and_template_string() {
        let as_bool: UpxWrapper = serde_yaml_ng::from_str("upx:\n  enabled: true\n").unwrap();
        assert_eq!(as_bool.upx[0].enabled, Some(StringOrBool::Bool(true)));

        let as_tmpl: UpxWrapper =
            serde_yaml_ng::from_str("upx:\n  enabled: \"{{ if IsSnapshot }}false{{ endif }}\"\n")
                .unwrap();
        assert_eq!(
            as_tmpl.upx[0].enabled,
            Some(StringOrBool::String(
                "{{ if IsSnapshot }}false{{ endif }}".into()
            ))
        );
    }

    #[test]
    fn full_flag_set_deserializes() {
        // `--brute` here only shows that any flag parses; it is no recommendation.
        let w: UpxWrapper = serde_yaml_ng::from_str(
            "upx:\n  - id: pack\n    binary: /opt/upx\n    args: [\"-9\", \"--brute\"]\n    required: true\n    targets: [\"x86_64-unknown-linux-gnu\"]\n    compress: \"9\"\n    lzma: true\n    brute: false\n    timeout: 90s\n    ids: [\"cli\"]\n",
        )
        .unwrap();
        let c = &w.upx[0];
        assert_eq!(c.binary, "/opt/upx");
        assert_eq!(c.args, vec!["-9", "--brute"]);
        assert!(c.required);
        assert_eq!(c.targets.as_deref().unwrap(), ["x86_64-unknown-linux-gnu"]);
        assert_eq!(c.compress.as_deref(), Some("9"));
        assert_eq!(c.lzma, Some(true));
        assert_eq!(c.brute, Some(false));
        assert_eq!(
            c.timeout.map(|t| t.duration()),
            Some(std::time::Duration::from_secs(90))
        );
        assert_eq!(c.ids.as_deref().unwrap(), ["cli"]);
    }
}
