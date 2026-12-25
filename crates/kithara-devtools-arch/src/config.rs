use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use kithara_devtools_context::common::project::load_optional_config;
use kithara_devtools_ratchet::{parse, thresholds::Thresholds};
use serde::Deserialize;

#[derive(Debug, Default, Clone)]
pub(crate) struct ArchConfig {
    pub(crate) canonical_types: CanonicalTypesConfig,
    pub(crate) direction: DirectionConfig,
    pub(crate) module_layers: ModuleLayersConfig,
    pub(crate) thresholds: ThresholdsConfig,
}

impl kithara_devtools_ratchet::CheckConfig for ArchConfig {}

impl ArchConfig {
    pub(crate) fn load_with_thresholds(
        dir: &Path,
        thresholds: &Thresholds,
        built_ins: &[&str],
    ) -> Result<Self> {
        Ok(Self {
            direction: load_optional_config(&dir.join("direction.toml"), "config")?,
            canonical_types: load_optional_config(&dir.join("canonical-types.toml"), "config")?,
            thresholds: thresholds.built_ins(built_ins)?,
            module_layers: load_optional_config(&dir.join("module-layers.toml"), "config")?,
        })
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DirectionConfig {
    #[serde(default)]
    pub(crate) exemptions: BTreeMap<String, String>,
    #[serde(default, rename = "layer")]
    pub(crate) layers: Vec<Layer>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Layer {
    pub(crate) name: String,
    pub(crate) crates: Vec<String>,
    pub(crate) index: u32,
    #[serde(default)]
    pub(crate) isolated: bool,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CanonicalTypesConfig {
    #[serde(default, rename = "canonical")]
    pub(crate) entries: Vec<CanonicalType>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanonicalType {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) owner: String,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ThresholdsConfig {
    #[serde(default)]
    pub(crate) arc_clone_hotspots: WarnThreshold,
    #[serde(default)]
    pub(crate) args_wrapper_struct: ArgsWrapperStructThreshold,
    #[serde(default)]
    pub(crate) build_script_hygiene: BuildScriptHygieneThreshold,
    #[serde(default)]
    pub(crate) cancel_root_sites: ForbiddenSitesThreshold,
    #[serde(default)]
    pub(crate) cfg_density: CfgDensityThreshold,
    #[serde(default)]
    pub(crate) dead_exports: DeadExportsThreshold,
    #[serde(default)]
    pub(crate) dep_boundaries: DepBoundariesThreshold,
    #[serde(default)]
    pub(crate) dep_quarantine: DepQuarantineThreshold,
    #[serde(default)]
    pub(crate) dsp_kernel_routes: DspKernelRoutesThreshold,
    #[serde(default)]
    pub(crate) facade_pool_owner: FacadePoolOwnerThreshold,
    #[serde(default)]
    pub(crate) field_always_constant: FieldCallSitesThreshold,
    #[serde(default)]
    pub(crate) field_always_equals_other_field: FieldCallSitesThreshold,
    #[serde(default)]
    pub(crate) field_passthrough: FieldPassthroughThreshold,
    #[serde(default)]
    pub(crate) file_density: FileDensityThreshold,
    #[serde(default)]
    pub(crate) file_size: FileSizeThreshold,
    #[serde(default)]
    pub(crate) firewheel_dsp_facade: FirewheelDspFacadeThreshold,
    #[serde(default)]
    pub(crate) flat_directory: FlatDirectoryThreshold,
    #[serde(default)]
    pub(crate) fn_arg_count: FnArgCountThreshold,
    #[serde(default)]
    pub(crate) fn_cyclomatic: FnCyclomaticThreshold,
    #[serde(default)]
    pub(crate) forbidden_sites: ForbiddenSitesThreshold,
    #[serde(default)]
    pub(crate) generic_param_count: GenericParamCountThreshold,
    #[serde(default)]
    pub(crate) god_module: GodModuleThreshold,
    #[serde(default)]
    pub(crate) god_struct: GodStructThreshold,
    #[serde(default)]
    pub(crate) god_trait: GodTraitThreshold,
    #[serde(default)]
    pub(crate) max_nesting: MaxNestingThreshold,
    #[serde(default)]
    pub(crate) mixed_entities: MixedEntitiesThreshold,
    #[serde(default)]
    pub(crate) module_fan_out: ModuleFanOutThreshold,
    #[serde(default)]
    pub(crate) multi_constructor: MultiConstructorThreshold,
    #[serde(default)]
    pub(crate) no_lib_statics: NoLibStaticsThreshold,
    #[serde(default)]
    pub(crate) platform_layer_hygiene: PlatformLayerHygieneThreshold,
    #[serde(default)]
    pub(crate) pub_struct_open_fields: WarnThreshold,
    #[serde(default)]
    pub(crate) readme_presence: ReadmePresenceThreshold,
    #[serde(default)]
    pub(crate) redundant_accessors: RedundantAccessorsThreshold,
    #[serde(default)]
    pub(crate) redundant_reexport: RedundantReexportThreshold,
    #[serde(default)]
    pub(crate) shared_state: SharedStateThreshold,
    #[serde(default)]
    pub(crate) single_impl_size: SingleImplSizeThreshold,
    #[serde(default)]
    pub(crate) single_word_filenames: SingleWordFilenamesThreshold,
    #[serde(default)]
    pub(crate) smoothing_primitive_sites: ForbiddenSitesThreshold,
    #[serde(default)]
    pub(crate) tokio_dep_quarantine: DepQuarantineThreshold,
    #[serde(default)]
    pub(crate) trait_impl_count: TraitImplCountThreshold,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MultiConstructorThreshold {
    #[serde(default = "default_canonical_ctor_names")]
    pub(crate) canonical_names: Vec<String>,
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
}

fn owned_strings(items: &[&str]) -> Vec<String> {
    items.iter().copied().map(str::to_string).collect()
}

fn default_canonical_ctor_names() -> Vec<String> {
    owned_strings(&["new", "default"])
}

impl Default for MultiConstructorThreshold {
    fn default() -> Self {
        Self {
            canonical_names: default_canonical_ctor_names(),
            exempt_files: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FieldPassthroughThreshold {
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_transparent_wrappers")]
    pub(crate) transparent_wrappers: Vec<String>,
    #[serde(default = "default_field_passthrough_max_depth")]
    pub(crate) max_depth: usize,
}

const fn default_field_passthrough_max_depth() -> usize {
    8
}

fn default_transparent_wrappers() -> Vec<String> {
    owned_strings(&["Arc", "Rc", "Box", "RefCell", "Cell", "Mutex", "RwLock"])
}

impl Default for FieldPassthroughThreshold {
    fn default() -> Self {
        Self {
            exempt_files: Vec::new(),
            max_depth: default_field_passthrough_max_depth(),
            transparent_wrappers: default_transparent_wrappers(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ArgsWrapperStructThreshold {
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_args_wrapper_min_call_sites")]
    pub(crate) min_call_sites: usize,
    #[serde(default = "default_args_wrapper_min_fields")]
    pub(crate) min_fields: usize,
}

impl Default for ArgsWrapperStructThreshold {
    fn default() -> Self {
        Self {
            min_fields: default_args_wrapper_min_fields(),
            min_call_sites: default_args_wrapper_min_call_sites(),
            exempt_files: Vec::new(),
        }
    }
}

const fn default_args_wrapper_min_fields() -> usize {
    5
}

const fn default_args_wrapper_min_call_sites() -> usize {
    2
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FieldCallSitesThreshold {
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
    #[serde(default = "default_field_always_min_call_sites")]
    pub(crate) min_call_sites: usize,
}

impl Default for FieldCallSitesThreshold {
    fn default() -> Self {
        Self {
            min_call_sites: default_field_always_min_call_sites(),
            exempt_files: Vec::new(),
        }
    }
}

const fn default_field_always_min_call_sites() -> usize {
    3
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RedundantReexportThreshold {
    /// Sub-checks: `explicit_duplicate` (R1) and `associated_type_leak` (R2).
    #[serde(default = "default_redundant_reexport_detect")]
    pub(crate) detect: Vec<String>,
    /// Exempt type names without crate prefix.
    #[serde(default)]
    pub(crate) exempt: Vec<String>,
}

impl Default for RedundantReexportThreshold {
    fn default() -> Self {
        Self {
            detect: default_redundant_reexport_detect(),
            exempt: Vec::new(),
        }
    }
}

fn default_redundant_reexport_detect() -> Vec<String> {
    owned_strings(&["explicit_duplicate", "associated_type_leak"])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CfgDensityThreshold {
    #[serde(default)]
    pub(crate) exclude_globs: Vec<String>,
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
    pub(crate) deny: usize,
    pub(crate) warn: usize,
}

impl Default for CfgDensityThreshold {
    fn default() -> Self {
        Self {
            warn: 5,
            deny: 10,
            exempt_crates: Vec::new(),
            exclude_globs: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileSizeThreshold {
    #[serde(default)]
    pub(crate) exclude_globs: Vec<String>,
    pub(crate) deny: usize,
    pub(crate) warn: usize,
}

impl Default for FileSizeThreshold {
    fn default() -> Self {
        Self {
            warn: 400,
            deny: 1000,
            exclude_globs: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileDensityThreshold {
    pub(crate) deny_fns_per_type: f64,
    pub(crate) warn_fns_per_type: f64,
    pub(crate) min_fns_to_evaluate: usize,
}

impl Default for FileDensityThreshold {
    fn default() -> Self {
        Self {
            warn_fns_per_type: 25.0,
            deny_fns_per_type: 40.0,
            min_fns_to_evaluate: 20,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SharedStateThreshold {
    #[serde(default = "default_shared_state_patterns")]
    pub(crate) patterns: Vec<String>,
    pub(crate) deny: usize,
    pub(crate) warn: usize,
}

impl Default for SharedStateThreshold {
    fn default() -> Self {
        Self {
            warn: 3,
            deny: 5,
            patterns: default_shared_state_patterns(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct WarnThreshold {
    pub(crate) warn: usize,
}

impl Default for WarnThreshold {
    fn default() -> Self {
        Self { warn: 3 }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GodModuleThreshold {
    /// Per-crate warn threshold overrides.
    #[serde(default)]
    pub(crate) overrides: BTreeMap<String, usize>,
    /// Warn threshold for `pub`/`pub(crate)` items per module file.
    pub(crate) warn: usize,
}

impl Default for GodModuleThreshold {
    fn default() -> Self {
        Self {
            warn: 8,
            overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GodStructThreshold {
    /// Standard trait names excluded from method counts.
    #[serde(default = "default_std_traits")]
    pub(crate) std_traits: Vec<String>,
    /// Substantial methods per type across all impls (excludes thin forwarders, tests, `std_traits`).
    pub(crate) warn: usize,
}

impl Default for GodStructThreshold {
    fn default() -> Self {
        Self {
            warn: 15,
            std_traits: default_std_traits(),
        }
    }
}

fn default_std_traits() -> Vec<String> {
    owned_strings(&[
        "Drop",
        "Default",
        "Clone",
        "Copy",
        "Debug",
        "Display",
        "PartialEq",
        "Eq",
        "PartialOrd",
        "Ord",
        "Hash",
        "From",
        "Into",
        "TryFrom",
        "TryInto",
        "AsRef",
        "AsMut",
        "Borrow",
        "BorrowMut",
        "Deref",
        "DerefMut",
        "Add",
        "Sub",
        "Mul",
        "Div",
        "Rem",
        "Neg",
        "AddAssign",
        "SubAssign",
        "MulAssign",
        "DivAssign",
        "RemAssign",
        "Not",
        "BitAnd",
        "BitOr",
        "BitXor",
        "Shl",
        "Shr",
        "BitAndAssign",
        "BitOrAssign",
        "BitXorAssign",
        "ShlAssign",
        "ShrAssign",
        "Index",
        "IndexMut",
        "Read",
        "Write",
        "Seek",
        "BufRead",
        "Iterator",
        "IntoIterator",
        "DoubleEndedIterator",
        "ExactSizeIterator",
        "FromIterator",
        "Extend",
        "FromStr",
        "ToString",
        "ToOwned",
        "Send",
        "Sync",
        "Unpin",
    ])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GodTraitThreshold {
    pub(crate) warn: usize,
}

impl Default for GodTraitThreshold {
    fn default() -> Self {
        Self { warn: 7 }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FnArgCountThreshold {
    /// Argument-count warn threshold excluding `self`.
    pub(crate) warn: usize,
}

impl Default for FnArgCountThreshold {
    fn default() -> Self {
        Self { warn: 5 }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FnCyclomaticThreshold {
    pub(crate) deny: usize,
}

impl Default for FnCyclomaticThreshold {
    fn default() -> Self {
        Self { deny: 15 }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModuleFanOutThreshold {
    #[serde(default)]
    pub(crate) overrides: BTreeMap<String, usize>,
    /// Warn threshold for distinct sibling-module imports per file.
    pub(crate) warn: usize,
}

impl Default for ModuleFanOutThreshold {
    fn default() -> Self {
        Self {
            warn: 4,
            overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct NoLibStaticsThreshold {
    /// Crate names exempt from the singleton rule.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DspKernelRoutesThreshold {
    #[serde(default)]
    pub(crate) bench_dir: String,
    #[serde(default)]
    pub(crate) crate_src_dir: String,
    /// Enables the configured DSP route policy.
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) route_dir: String,
    #[serde(default)]
    pub(crate) route_table: String,
    #[serde(default)]
    pub(crate) selection_patterns: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PlatformLayerHygieneThreshold {
    /// Enables the configured platform ownership policy.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Workspace-relative root with trailing slash.
    #[serde(default)]
    pub(crate) root: String,
    /// Files allowed to name `std::sync::Arc` directly.
    #[serde(default)]
    pub(crate) arc_owner_files: Vec<String>,
    /// Sub-directories skipped by the check.
    #[serde(default)]
    pub(crate) excluded_subtrees: Vec<String>,
    #[serde(default)]
    pub(crate) impl_subtrees: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ForbiddenSitesThreshold {
    pub(crate) allowed_files: Vec<String>,
    pub(crate) exempt_crates: Vec<String>,
    pub(crate) patterns: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FirewheelDspFacadeThreshold {
    #[serde(default)]
    pub(crate) allowed_files: Vec<String>,
    #[serde(default)]
    pub(crate) modules: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FacadePoolOwnerThreshold {
    /// Crates exempt from dual pool ownership checks.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DepQuarantineThreshold {
    pub(crate) allowed_crates: Vec<String>,
    pub(crate) exempt_crates: Vec<String>,
    pub(crate) quarantined: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DeadExportsThreshold {
    #[serde(default)]
    pub(crate) exempt: Vec<String>,
    /// Attribute segments marking external entry points (`no_mangle`, `wasm_bindgen`).
    #[serde(default)]
    pub(crate) export_attrs: Vec<String>,
    /// Path fragments `--fix` must never auto-delete.
    #[serde(default)]
    pub(crate) fix_protect_paths: Vec<String>,
    /// Crates skipped entirely.
    #[serde(default)]
    pub(crate) ignore_crates: Vec<String>,
    #[serde(default = "default_dead_exports_kinds")]
    pub(crate) kinds: Vec<String>,
    /// Test-only scaffolding crates.
    #[serde(default)]
    pub(crate) test_crates: Vec<String>,
}

impl Default for DeadExportsThreshold {
    fn default() -> Self {
        Self {
            kinds: default_dead_exports_kinds(),
            test_crates: Vec::new(),
            ignore_crates: Vec::new(),
            exempt: Vec::new(),
            fix_protect_paths: Vec::new(),
            export_attrs: Vec::new(),
        }
    }
}

fn default_dead_exports_kinds() -> Vec<String> {
    owned_strings(&[
        "fn", "method", "const", "static", "type", "struct", "enum", "trait",
    ])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GenericParamCountThreshold {
    pub(crate) warn_params: usize,
    pub(crate) warn_where: usize,
}

impl Default for GenericParamCountThreshold {
    fn default() -> Self {
        Self {
            warn_params: 3,
            warn_where: 4,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TraitImplCountThreshold {
    /// Per-file `impl Trait for X` warn threshold.
    pub(crate) warn: usize,
}

impl Default for TraitImplCountThreshold {
    fn default() -> Self {
        Self { warn: 6 }
    }
}

fn default_shared_state_patterns() -> Vec<String> {
    owned_strings(&[
        "Arc<Mutex<",
        "Arc<RwLock<",
        "Arc<parking_lot::Mutex<",
        "Arc<parking_lot::RwLock<",
        "Arc<tokio::sync::Mutex<",
        "Arc<tokio::sync::RwLock<",
    ])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FlatDirectoryThreshold {
    #[serde(default)]
    pub(crate) ignore_globs: Vec<String>,
    pub(crate) deny: usize,
    pub(crate) warn: usize,
}

impl Default for FlatDirectoryThreshold {
    fn default() -> Self {
        Self {
            warn: 7,
            deny: 12,
            ignore_globs: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MaxNestingThreshold {
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
    pub(crate) max_depth: usize,
}

impl Default for MaxNestingThreshold {
    fn default() -> Self {
        Self {
            max_depth: 2,
            exempt_crates: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReadmePresenceThreshold {
    #[serde(default)]
    pub(crate) exempt: Vec<String>,
    pub(crate) min_bytes: u64,
}

impl Default for ReadmePresenceThreshold {
    fn default() -> Self {
        Self {
            exempt: Vec::new(),
            min_bytes: 200,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AccessorSeverity {
    Off,
    Warn,
    Deny,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SingleImplSizeThreshold {
    pub(crate) deny_lines: usize,
    pub(crate) warn_lines: usize,
}

impl Default for SingleImplSizeThreshold {
    fn default() -> Self {
        Self {
            warn_lines: 200,
            deny_lines: 400,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SingleWordFilenamesThreshold {
    /// `warn`, `deny`, or `off`.
    pub(crate) severity: AccessorSeverity,
    /// Exempt filenames regardless of word count.
    pub(crate) exempt_filenames: Vec<String>,
    #[serde(default)]
    pub(crate) exempt_globs: Vec<String>,
    /// Max `_`-separated tokens in a filename stem.
    pub(crate) max_words: usize,
}

impl Default for SingleWordFilenamesThreshold {
    fn default() -> Self {
        Self {
            max_words: 1,
            exempt_filenames: default_single_word_exempt_filenames(),
            exempt_globs: Vec::new(),
            severity: AccessorSeverity::Warn,
        }
    }
}

fn default_single_word_exempt_filenames() -> Vec<String> {
    owned_strings(&["mod.rs", "lib.rs", "main.rs", "build.rs"])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RedundantAccessorsThreshold {
    pub(crate) p1_severity: AccessorSeverity,
    pub(crate) p2_severity: AccessorSeverity,
    pub(crate) p3_severity: AccessorSeverity,
    pub(crate) p4_severity: AccessorSeverity,
    /// Zero-arg methods that expose internal data.
    #[serde(default = "kithara_devtools_ratchet::parse::default_expose_methods")]
    pub(crate) expose_methods: Vec<String>,
    /// Return types signaling interior mutability (checked recursively).
    #[serde(default = "default_mutable_handle_types")]
    pub(crate) mutable_handle_types: Vec<String>,
    /// Single-arg constructors treated as transparent.
    #[serde(default = "kithara_devtools_ratchet::parse::default_wrapper_ctors")]
    pub(crate) wrapper_ctors: Vec<String>,
    /// Mutating method names matched against `self.<field>`.
    #[serde(default = "default_writer_methods")]
    pub(crate) writer_methods: Vec<String>,
    pub(crate) detect_delegate_passthrough: bool,
    pub(crate) detect_field_passthrough: bool,
    pub(crate) detect_mutation_handle: bool,
    pub(crate) detect_nested_shorthand: bool,
    pub(crate) ignore_deref: bool,
    pub(crate) public_only: bool,
}

impl Default for RedundantAccessorsThreshold {
    fn default() -> Self {
        Self {
            detect_field_passthrough: true,
            detect_nested_shorthand: true,
            detect_mutation_handle: true,
            detect_delegate_passthrough: true,
            p1_severity: AccessorSeverity::Warn,
            p2_severity: AccessorSeverity::Warn,
            p3_severity: AccessorSeverity::Deny,
            p4_severity: AccessorSeverity::Warn,
            public_only: true,
            ignore_deref: true,
            mutable_handle_types: default_mutable_handle_types(),
            writer_methods: default_writer_methods(),
            wrapper_ctors: parse::default_wrapper_ctors(),
            expose_methods: parse::default_expose_methods(),
        }
    }
}

fn default_mutable_handle_types() -> Vec<String> {
    owned_strings(&[
        "AtomicBool",
        "AtomicI8",
        "AtomicI16",
        "AtomicI32",
        "AtomicI64",
        "AtomicIsize",
        "AtomicU8",
        "AtomicU16",
        "AtomicU32",
        "AtomicU64",
        "AtomicUsize",
        "AtomicPtr",
        "Cell",
        "RefCell",
        "OnceCell",
        "LazyLock",
        "Mutex",
        "RwLock",
        "Notify",
        "Semaphore",
        "Condvar",
    ])
}

fn default_writer_methods() -> Vec<String> {
    owned_strings(&[
        "store",
        "swap",
        "fetch_add",
        "fetch_sub",
        "fetch_or",
        "fetch_and",
        "fetch_xor",
        "fetch_max",
        "fetch_min",
        "fetch_update",
        "try_update",
        "fetch_nand",
        "compare_exchange",
        "compare_exchange_weak",
        "set",
        "replace",
        "replace_with",
        "take",
        "swap",
        "write",
        "send",
        "send_replace",
        "send_modify",
        "notify_one",
        "notify_all",
        "notify_waiters",
    ])
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MixedEntitiesThreshold {
    pub(crate) deny: usize,
    /// Minimum `fn` count across all impls for a sizable type.
    pub(crate) min_fns_per_type: usize,
    /// Minimum `impl` block count for a sizable type.
    pub(crate) min_impl_blocks: usize,
    pub(crate) warn: usize,
}

impl Default for MixedEntitiesThreshold {
    fn default() -> Self {
        Self {
            min_fns_per_type: 5,
            min_impl_blocks: 3,
            warn: 2,
            deny: 3,
        }
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModuleLayersConfig {
    #[serde(default, rename = "crate")]
    pub(crate) crates: Vec<CrateLayers>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct CrateLayers {
    pub(crate) name: String,
    #[serde(default, rename = "layer")]
    pub(crate) layers: Vec<ModuleLayer>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModuleLayer {
    pub(crate) name: String,
    pub(crate) paths: Vec<String>,
    pub(crate) index: u32,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DepBoundariesThreshold {
    pub(crate) rules: Vec<DependencyBoundary>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct DependencyBoundary {
    pub(crate) crates: Vec<String>,
    pub(crate) forbidden: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BuildScriptHygieneThreshold {
    pub(crate) forbidden_inputs: Vec<String>,
    pub(crate) require_rerun_directive: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_ownership_requires_explicit_subjects() {
        let thresholds = ThresholdsConfig::default();
        assert_eq!(thresholds.field_passthrough.max_depth, 8);
        assert!(thresholds.cancel_root_sites.patterns.is_empty());
        assert!(thresholds.smoothing_primitive_sites.patterns.is_empty());
        assert!(thresholds.firewheel_dsp_facade.modules.is_empty());
        assert!(thresholds.tokio_dep_quarantine.quarantined.is_empty());
        assert!(thresholds.platform_layer_hygiene.root.is_empty());
        assert!(thresholds.platform_layer_hygiene.arc_owner_files.is_empty());
        assert!(!thresholds.dsp_kernel_routes.enabled);
        assert!(thresholds.dsp_kernel_routes.crate_src_dir.is_empty());
        assert!(thresholds.dsp_kernel_routes.route_dir.is_empty());
        assert!(thresholds.dsp_kernel_routes.route_table.is_empty());
        assert!(thresholds.dsp_kernel_routes.bench_dir.is_empty());
        assert!(thresholds.dsp_kernel_routes.selection_patterns.is_empty());
    }

    #[test]
    fn configured_ownership_subjects_override_neutral_defaults() {
        let thresholds: ThresholdsConfig = toml::from_str(
            r#"
[cancel_root_sites]
patterns = ["Shutdown::forever"]

[smoothing_primitive_sites]
patterns = ["MySmoother::new"]

[firewheel_dsp_facade]
modules = ["dsp::mix"]

[tokio_dep_quarantine]
quarantined = ["other-runtime"]

[platform_layer_hygiene]
enabled = true
root = "packages/platform/src/"
arc_owner_files = ["packages/platform/src/owner.rs"]

[dsp_kernel_routes]
enabled = true
crate_src_dir = "crates/kithara-dsp/src/"
route_dir = "crates/kithara-dsp/src/backend/route/"
route_table = "crates/kithara-dsp/src/backend/route/table.rs"
bench_dir = "crates/kithara-dsp/benches/"
selection_patterns = ["Level::new"]
"#,
        )
        .expect("explicit ownership subjects");

        assert_eq!(thresholds.cancel_root_sites.patterns, ["Shutdown::forever"]);
        assert_eq!(
            thresholds.smoothing_primitive_sites.patterns,
            ["MySmoother::new"]
        );
        assert_eq!(thresholds.firewheel_dsp_facade.modules, ["dsp::mix"]);
        assert_eq!(
            thresholds.tokio_dep_quarantine.quarantined,
            ["other-runtime"]
        );
        assert!(thresholds.platform_layer_hygiene.enabled);
        assert_eq!(
            thresholds.platform_layer_hygiene.root,
            "packages/platform/src/"
        );
        assert_eq!(
            thresholds.platform_layer_hygiene.arc_owner_files,
            ["packages/platform/src/owner.rs"]
        );
        assert!(thresholds.dsp_kernel_routes.enabled);
        assert_eq!(
            thresholds.dsp_kernel_routes.crate_src_dir,
            "crates/kithara-dsp/src/"
        );
        assert_eq!(
            thresholds.dsp_kernel_routes.selection_patterns,
            ["Level::new"]
        );
    }

    #[test]
    fn partial_config_keeps_generic_defaults_and_does_not_select_ownership() {
        let thresholds: ThresholdsConfig = toml::from_str(
            r#"
[field_passthrough]
exempt_files = ["crates/demo/src/lib.rs"]

[cancel_root_sites]
exempt_crates = ["kithara-demo"]

[smoothing_primitive_sites]
allowed_files = ["crates/demo/src/gain.rs"]

[firewheel_dsp_facade]
allowed_files = ["crates/demo/src/param.rs"]

[tokio_dep_quarantine]
allowed_crates = ["kithara-demo"]

[platform_layer_hygiene]
excluded_subtrees = ["demo/"]
"#,
        )
        .expect("a partial thresholds document");

        assert_eq!(thresholds.field_passthrough.max_depth, 8);
        assert_eq!(
            thresholds.field_passthrough.transparent_wrappers,
            ["Arc", "Rc", "Box", "RefCell", "Cell", "Mutex", "RwLock"]
        );
        assert!(thresholds.cancel_root_sites.patterns.is_empty());
        assert!(thresholds.smoothing_primitive_sites.patterns.is_empty());
        assert!(thresholds.firewheel_dsp_facade.modules.is_empty());
        assert!(thresholds.tokio_dep_quarantine.quarantined.is_empty());
        assert!(thresholds.platform_layer_hygiene.root.is_empty());
        assert!(thresholds.platform_layer_hygiene.arc_owner_files.is_empty());
        assert!(!thresholds.platform_layer_hygiene.enabled);
        assert!(!thresholds.dsp_kernel_routes.enabled);
        assert!(thresholds.dsp_kernel_routes.crate_src_dir.is_empty());
    }

    #[test]
    fn ownership_config_rejects_unknown_fields_and_invalid_enable_values() {
        assert!(
            toml::from_str::<ThresholdsConfig>("[platform_layer_hygiene]\nenabled='yes'").is_err()
        );
        assert!(
            toml::from_str::<ThresholdsConfig>(
                "[platform_layer_hygiene]\nenabled=true\nunknown=true"
            )
            .is_err()
        );
    }
}
