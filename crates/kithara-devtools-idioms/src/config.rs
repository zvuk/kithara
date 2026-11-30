use std::path::{Path, PathBuf};

use anyhow::Result;
use kithara_devtools_context::common::project::load_optional_config;
use serde::Deserialize;

#[derive(Debug, Default, Clone, kithara_config::Config)]
#[config(builder(none), fields(nested))]
pub(crate) struct IdiomsConfig {
    pub(crate) thresholds: ThresholdsConfig,
}

impl IdiomsConfig {
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        Ok(Self {
            thresholds: load_optional_config(&dir.join("thresholds.toml"), "idioms config")?,
        })
    }
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(nested))]
pub(crate) struct ThresholdsConfig {
    #[serde(default)]
    pub(crate) accumulator_loops: AccumulatorLoopsConfig,
    #[serde(default)]
    pub(crate) arc_mutex_collection: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) await_under_guard: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) box_concrete_type: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) branch_chains: BranchChainsConfig,
    #[serde(default)]
    pub(crate) const_group_enum_shape: ConstGroupEnumShapeConfig,
    #[serde(default)]
    pub(crate) derivable_deref: DerivableConfig,
    #[serde(default)]
    pub(crate) derivable_from: DerivableConfig,
    #[serde(default)]
    pub(crate) derivable_delegation: DerivableDelegationConfig,
    #[serde(default)]
    pub(crate) derivable_event: EventConfig,
    #[serde(default)]
    pub(crate) derivable_getter: DerivableGetterConfig,
    #[serde(default)]
    pub(crate) derivable_built_default: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_clone: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_control: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_control_painter: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_debug: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_default: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_display: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_enum_str: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_error: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_into_probe_arg: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_mirror: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_patch: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_phase: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_ranged: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_serialize: DerivableRangedConfig,
    #[serde(default)]
    pub(crate) derivable_skin_walk: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) derivable_variants: ProductDeriveConfig,
    #[serde(default)]
    pub(crate) fat_loop_body: FatLoopBodyConfig,
    #[serde(default)]
    pub(crate) function_branch_density: FunctionBranchDensityConfig,
    #[serde(default)]
    pub(crate) guard_cascade: GuardCascadeConfig,
    #[serde(default)]
    pub(crate) loop_allocation: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) loop_flag_accumulator: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) manual_question_mark: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) multi_accumulator_loop: MultiAccumulatorLoopConfig,
    #[serde(default)]
    pub(crate) nested_if_let_pyramid: NestedIfLetPyramidConfig,
    #[serde(default)]
    pub(crate) no_passthrough_builder: NoPassthroughBuilderConfig,
    #[serde(default)]
    pub(crate) parallel_loops: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) pointwise_loop: ExemptFilesConfig,
    #[serde(default)]
    pub(crate) retry_fallback: RetryFallbackConfig,
    #[serde(default)]
    pub(crate) thin_wrapper_economy: ThinWrapperEconomyConfig,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DerivableConfig {
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
}

impl Default for DerivableConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(default, deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct EventConfig {
    pub(crate) enabled: bool,
    /// The workspace-relative owner may implement the selected Event contract manually.
    pub(crate) owner_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DerivableSeverity {
    #[default]
    Warn,
    Deny,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(default, deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DerivableRangedConfig {
    pub(crate) severity: DerivableSeverity,
    pub(crate) enabled: bool,
}

impl Default for DerivableRangedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            severity: DerivableSeverity::Deny,
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(default, deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ProductDeriveConfig {
    pub(crate) severity: DerivableSeverity,
    pub(crate) enabled: bool,
}

impl Default for ProductDeriveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            severity: DerivableSeverity::Deny,
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DerivableGetterConfig {
    #[serde(default)]
    pub(crate) severity: DerivableSeverity,
    #[serde(default = "default_blocking_impl_attrs")]
    pub(crate) blocking_impl_attrs: Vec<String>,
    #[serde(default = "default_qualified_deref_remaps")]
    pub(crate) qualified_deref_remaps: Vec<QualifiedDerefRemap>,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct QualifiedDerefRemap {
    pub(crate) field_type: String,
    pub(crate) scoped_name: String,
}

fn default_qualified_deref_remaps() -> Vec<QualifiedDerefRemap> {
    vec![QualifiedDerefRemap {
        field_type: "PathBuf".into(),
        scoped_name: "Path".into(),
    }]
}

impl Default for DerivableGetterConfig {
    fn default() -> Self {
        Self {
            blocking_impl_attrs: default_blocking_impl_attrs(),
            enabled: true,
            qualified_deref_remaps: default_qualified_deref_remaps(),
            severity: DerivableSeverity::Warn,
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DerivableDelegationConfig {
    #[serde(default)]
    pub(crate) severity: DerivableSeverity,
    #[serde(default = "default_blocking_impl_attrs")]
    pub(crate) blocking_impl_attrs: Vec<String>,
    #[serde(default = "default_keep_manual_method_attrs")]
    pub(crate) keep_manual_method_attrs: Vec<String>,
    #[serde(default = "default_delegation_enabled")]
    pub(crate) enabled: bool,
    #[serde(default = "default_inherent_delegation_methods")]
    pub(crate) inherent_min_methods: usize,
    #[serde(default = "default_trait_delegation_methods")]
    pub(crate) trait_min_methods: usize,
}

const fn default_delegation_enabled() -> bool {
    true
}

const fn default_trait_delegation_methods() -> usize {
    2
}

const fn default_inherent_delegation_methods() -> usize {
    2
}

fn default_blocking_impl_attrs() -> Vec<String> {
    vec![
        "async_trait".into(),
        "uniffi::export".into(),
        "wasm_bindgen".into(),
    ]
}

const fn default_keep_manual_method_attrs() -> Vec<String> {
    Vec::new()
}

impl Default for DerivableDelegationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trait_min_methods: default_trait_delegation_methods(),
            inherent_min_methods: default_inherent_delegation_methods(),
            blocking_impl_attrs: default_blocking_impl_attrs(),
            keep_manual_method_attrs: default_keep_manual_method_attrs(),
            severity: DerivableSeverity::Warn,
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ExemptFilesConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
}

impl Default for ExemptFilesConfig {
    fn default() -> Self {
        Self {
            exempt_files: default_exempt_files(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FatLoopBodyConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_for_stmt_threshold")]
    pub(crate) for_stmt_threshold: usize,
    #[serde(default = "default_loop_stmt_threshold")]
    pub(crate) loop_stmt_threshold: usize,
    #[serde(default = "default_nested_ctrl_threshold")]
    pub(crate) nested_ctrl_threshold: usize,
    #[serde(default = "default_while_stmt_threshold")]
    pub(crate) while_stmt_threshold: usize,
}

const fn default_for_stmt_threshold() -> usize {
    6
}
const fn default_while_stmt_threshold() -> usize {
    6
}
const fn default_loop_stmt_threshold() -> usize {
    4
}
const fn default_nested_ctrl_threshold() -> usize {
    1
}

impl Default for FatLoopBodyConfig {
    fn default() -> Self {
        Self {
            for_stmt_threshold: default_for_stmt_threshold(),
            while_stmt_threshold: default_while_stmt_threshold(),
            loop_stmt_threshold: default_loop_stmt_threshold(),
            nested_ctrl_threshold: default_nested_ctrl_threshold(),
            exempt_files: default_exempt_files(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ConstGroupEnumShapeConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_min_group_size")]
    pub(crate) min_group_size: usize,
    #[serde(default = "default_min_prefix_chars")]
    pub(crate) min_prefix_chars: usize,
}

const fn default_min_group_size() -> usize {
    3
}
const fn default_min_prefix_chars() -> usize {
    3
}

impl Default for ConstGroupEnumShapeConfig {
    fn default() -> Self {
        Self {
            min_group_size: default_min_group_size(),
            min_prefix_chars: default_min_prefix_chars(),
            exempt_files: default_exempt_files(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct NestedIfLetPyramidConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_pyramid_min_depth")]
    pub(crate) min_depth: usize,
}

const fn default_pyramid_min_depth() -> usize {
    2
}

impl Default for NestedIfLetPyramidConfig {
    fn default() -> Self {
        Self {
            min_depth: default_pyramid_min_depth(),
            exempt_files: default_exempt_files(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct BranchChainsConfig {
    /// Glob patterns relative to the workspace root that exempt a file from
    /// the check.
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// If false, `if let` chains are excluded (they often have no `match` form).
    #[serde(default)]
    pub(crate) count_if_let: bool,
    /// Threshold for any chain regardless of structure — generic cognitive-load
    /// signal.
    #[serde(default = "default_general_arms")]
    pub(crate) general_arms: usize,
    /// Threshold for heterogeneous chains (arms test unrelated predicates).
    /// Hint: extract predicates or build a tag enum + match.
    #[serde(default = "default_heterogeneous_arms")]
    pub(crate) heterogeneous_arms: usize,
    /// Threshold for homogeneous chains (all arms test the same expression
    /// with the same operator) — strongest match-conversion hint.
    #[serde(default = "default_homogeneous_arms")]
    pub(crate) homogeneous_arms: usize,
}

impl Default for BranchChainsConfig {
    fn default() -> Self {
        Self {
            homogeneous_arms: default_homogeneous_arms(),
            heterogeneous_arms: default_heterogeneous_arms(),
            general_arms: default_general_arms(),
            count_if_let: false,
            exempt_files: default_exempt_files(),
        }
    }
}

const fn default_homogeneous_arms() -> usize {
    3
}
const fn default_heterogeneous_arms() -> usize {
    4
}
const fn default_general_arms() -> usize {
    5
}
fn default_exempt_files() -> Vec<String> {
    ["**/tests/**", "**/benches/**"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct GuardCascadeConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Macro idents that count as terminators in the guard body
    /// (`panic!()`, `bail!()`, …).
    #[serde(default = "default_terminator_macros")]
    pub(crate) terminator_macros: Vec<String>,
    /// Threshold for consecutive guard statements (early-return ifs and
    /// let-else) inside one block to flag the block as a guard cascade.
    #[serde(default = "default_cascade_warn_streak")]
    pub(crate) warn_streak: usize,
}

impl Default for GuardCascadeConfig {
    fn default() -> Self {
        Self {
            warn_streak: default_cascade_warn_streak(),
            terminator_macros: default_terminator_macros(),
            exempt_files: default_exempt_files(),
        }
    }
}

const fn default_cascade_warn_streak() -> usize {
    4
}

fn default_terminator_macros() -> Vec<String> {
    [
        "panic",
        "bail",
        "todo",
        "unreachable",
        "unimplemented",
        "ensure",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FunctionBranchDensityConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Warn when a single function body owns more than this many branch
    /// decisions (if / match-dispatch / loop / `&&` / `||` / let-else).
    /// Density is attributed to the function that *owns* the branches, not
    /// to thin callers that merely route into dense callees. Always a
    /// warning — never escalated. Existing code that breaches the threshold
    /// is technical debt, not an accepted floor; the detector keeps firing
    /// on every audit run so the noise stays visible until restructured.
    #[serde(default = "default_density_warn_own")]
    pub(crate) warn_own: usize,
}

impl Default for FunctionBranchDensityConfig {
    fn default() -> Self {
        Self {
            warn_own: default_density_warn_own(),
            exempt_files: default_exempt_files(),
        }
    }
}

const fn default_density_warn_own() -> usize {
    12
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct AccumulatorLoopsConfig {
    /// Patterns to detect: `push`, `extend`, `sum` (numeric `+=`/`-=`),
    /// `count` (conditional `+= 1` inside an `if`).
    #[serde(default = "default_accumulator_patterns")]
    pub(crate) detect: Vec<String>,
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Skip loops with `break`/`continue`/`return` inside the body — converting
    /// to an iterator chain there changes control flow semantics.
    #[serde(default = "default_true")]
    pub(crate) ignore_with_break: bool,
}

impl Default for AccumulatorLoopsConfig {
    fn default() -> Self {
        Self {
            detect: default_accumulator_patterns(),
            ignore_with_break: true,
            exempt_files: default_exempt_files(),
        }
    }
}

fn default_accumulator_patterns() -> Vec<String> {
    ["push", "extend", "sum", "count"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct NoPassthroughBuilderConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Minimum number of input fields routed straight through to the
    /// target builder before the function is flagged. Below this
    /// threshold a 2-3 field carrier is considered too small to be
    /// worth removing.
    #[serde(default = "default_min_passthrough_fields")]
    pub(crate) min_passthrough_fields: usize,
}

impl Default for NoPassthroughBuilderConfig {
    fn default() -> Self {
        Self {
            min_passthrough_fields: default_min_passthrough_fields(),
            exempt_files: default_exempt_files(),
        }
    }
}

const fn default_min_passthrough_fields() -> usize {
    4
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ThinWrapperEconomyConfig {
    #[serde(default = "default_min_net_saved_lines")]
    pub(crate) min_net_saved_lines: usize,
}

impl Default for ThinWrapperEconomyConfig {
    fn default() -> Self {
        Self {
            min_net_saved_lines: default_min_net_saved_lines(),
        }
    }
}

const fn default_min_net_saved_lines() -> usize {
    10
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct MultiAccumulatorLoopConfig {
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Skip loops with `break`/`continue`/`return` inside.
    #[serde(default = "default_true")]
    pub(crate) ignore_with_break: bool,
}

impl Default for MultiAccumulatorLoopConfig {
    fn default() -> Self {
        Self {
            ignore_with_break: true,
            exempt_files: default_exempt_files(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct RetryFallbackConfig {
    #[serde(default)]
    pub(crate) allowed_idents: Vec<String>,
    #[serde(default = "default_exempt_files")]
    pub(crate) exempt_files: Vec<String>,
    /// Identifiers this check refuses outright. Matched case-insensitively
    /// against the whole name, so only an exact spelling trips them.
    #[serde(default = "default_retry_forbidden_idents")]
    pub(crate) forbidden_idents: Vec<String>,
    /// Name fragments this check refuses. Matched case-insensitively anywhere
    /// in the name, which is what catches `read_or_fallback` and friends.
    #[serde(default = "default_retry_forbidden_substrings")]
    pub(crate) forbidden_substrings: Vec<String>,
}

impl Default for RetryFallbackConfig {
    fn default() -> Self {
        Self {
            allowed_idents: Vec::new(),
            exempt_files: default_exempt_files(),
            forbidden_idents: default_retry_forbidden_idents(),
            forbidden_substrings: default_retry_forbidden_substrings(),
        }
    }
}

fn default_retry_forbidden_idents() -> Vec<String> {
    [
        "attempt",
        "attempts",
        "retry",
        "retries",
        "retry_count",
        "retry_limit",
        "max_attempts",
        "max_retries",
        "fallback",
        "fall_back",
    ]
    .map(String::from)
    .to_vec()
}

fn default_retry_forbidden_substrings() -> Vec<String> {
    [
        "_retry",
        "_retries",
        "_with_retries",
        "_with_retry",
        "_with_fallback",
        "_or_fallback",
        "_or_retry",
        "try_or_",
        "try_then_",
        "fallback_",
    ]
    .map(String::from)
    .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_derives_are_opt_in_and_generic_derives_remain_enabled() {
        let thresholds = ThresholdsConfig::default();
        assert!(thresholds.derivable_from.enabled);
        assert!(thresholds.derivable_deref.enabled);
        assert!(thresholds.derivable_clone.enabled);
        assert!(!thresholds.derivable_event.enabled);
        assert!(!thresholds.derivable_ranged.enabled);
        assert!(!thresholds.derivable_into_probe_arg.enabled);
        assert!(!thresholds.derivable_mirror.enabled);
        assert!(!thresholds.derivable_built_default.enabled);
        assert!(!thresholds.derivable_skin_walk.enabled);
        assert!(!thresholds.derivable_patch.enabled);
        assert!(!thresholds.derivable_phase.enabled);
        assert!(!thresholds.derivable_control.enabled);
        assert!(!thresholds.derivable_control_painter.enabled);
        assert!(!thresholds.derivable_enum_str.enabled);
        assert!(!thresholds.derivable_variants.enabled);
    }

    #[test]
    fn explicit_product_policy_keeps_selection_and_strict_fields() {
        let config: ThresholdsConfig = toml::from_str(
            r#"
[derivable_event]
enabled = true
owner_path = "packages/events"

[derivable_mirror]
enabled = true

[derivable_ranged]
enabled = true
severity = "warn"
"#,
        )
        .expect("explicit product policy");
        assert!(config.derivable_event.enabled);
        assert_eq!(
            config.derivable_event.owner_path.as_deref(),
            Some(Path::new("packages/events"))
        );
        assert!(config.derivable_mirror.enabled);
        assert_eq!(config.derivable_mirror.severity, DerivableSeverity::Deny);
        assert!(config.derivable_ranged.enabled);
        assert_eq!(config.derivable_ranged.severity, DerivableSeverity::Warn);
        assert!(toml::from_str::<ThresholdsConfig>("[derivable_event]\nunknown=true").is_err());
        assert!(toml::from_str::<ThresholdsConfig>("[derivable_event]\nenabled='yes'").is_err());
        assert!(toml::from_str::<ThresholdsConfig>("[derivable_mirror]\nunknown=true").is_err());
    }

    #[test]
    fn exemption_only_config_preserves_defaults_and_strict_fields() -> Result<()> {
        let config: ExemptFilesConfig = toml::from_str("")?;
        assert_eq!(config.exempt_files, ["**/tests/**", "**/benches/**"]);
        assert_eq!(
            config.exempt_files,
            ExemptFilesConfig::default().exempt_files
        );

        let config: ExemptFilesConfig = toml::from_str("exempt_files = []")?;
        assert!(config.exempt_files.is_empty());
        assert!(toml::from_str::<ExemptFilesConfig>("unknown = []").is_err());
        Ok(())
    }

    #[test]
    fn exemption_only_sections_keep_their_toml_names() -> Result<()> {
        let sections = [
            "pointwise_loop",
            "loop_flag_accumulator",
            "parallel_loops",
            "manual_question_mark",
            "loop_allocation",
            "box_concrete_type",
            "arc_mutex_collection",
            "await_under_guard",
        ];
        for configured in [false, true] {
            let source = sections
                .iter()
                .map(|section| {
                    if configured {
                        format!("[{section}]\nexempt_files = ['custom.rs']\n")
                    } else {
                        format!("[{section}]\n")
                    }
                })
                .collect::<String>();
            let config: ThresholdsConfig = toml::from_str(&source)?;
            let expected = if configured {
                vec!["custom.rs".to_owned()]
            } else {
                default_exempt_files()
            };
            for section in [
                config.pointwise_loop,
                config.loop_flag_accumulator,
                config.parallel_loops,
                config.manual_question_mark,
                config.loop_allocation,
                config.box_concrete_type,
                config.arc_mutex_collection,
                config.await_under_guard,
            ] {
                assert_eq!(section.exempt_files, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn keep_manual_method_attrs_defaults_to_empty() -> Result<()> {
        let configured: DerivableDelegationConfig = toml::from_str("")?;

        assert!(configured.keep_manual_method_attrs.is_empty());
        assert!(
            DerivableDelegationConfig::default()
                .keep_manual_method_attrs
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn the_moved_idioms_defaults_match_the_constants_they_replace() {
        let thresholds = ThresholdsConfig::default();

        assert_eq!(thresholds.retry_fallback.forbidden_idents.len(), 10);
        assert!(
            thresholds
                .retry_fallback
                .forbidden_idents
                .iter()
                .any(|name| name == "max_retries")
        );
        assert!(
            thresholds
                .retry_fallback
                .forbidden_substrings
                .iter()
                .any(|fragment| fragment == "_or_fallback")
        );
    }
}
