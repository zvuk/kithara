use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use kithara_devtools_context::common::project::load_optional_config;
use serde::Deserialize;

#[derive(Debug, Default, Clone, kithara_config::Config)]
#[config(builder(none), fields(nested))]
pub(crate) struct ArchConfig {
    pub(crate) canonical_types: CanonicalTypesConfig,
    pub(crate) direction: DirectionConfig,
    pub(crate) module_layers: ModuleLayersConfig,
    pub(crate) thresholds: ThresholdsConfig,
}

impl ArchConfig {
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        Ok(Self {
            direction: load_optional_config(&dir.join("direction.toml"), "config")?,
            canonical_types: load_optional_config(&dir.join("canonical-types.toml"), "config")?,
            thresholds: load_optional_config(&dir.join("thresholds.toml"), "config")?,
            module_layers: load_optional_config(&dir.join("module-layers.toml"), "config")?,
        })
    }
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DirectionConfig {
    #[serde(default)]
    pub(crate) exemptions: BTreeMap<String, String>,
    #[serde(default, rename = "layer")]
    pub(crate) layers: Vec<Layer>,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct Layer {
    pub(crate) name: String,
    pub(crate) crates: Vec<String>,
    pub(crate) index: u32,
    #[serde(default)]
    pub(crate) isolated: bool,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct CanonicalTypesConfig {
    #[serde(default, rename = "canonical")]
    pub(crate) entries: Vec<CanonicalType>,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct CanonicalType {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) owner: String,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(nested))]
pub(crate) struct ThresholdsConfig {
    #[serde(default)]
    pub(crate) arc_clone_hotspots: WarnThreshold,
    #[serde(default)]
    pub(crate) args_wrapper_struct: ArgsWrapperStructThreshold,
    #[serde(default)]
    pub(crate) cancel_root_sites: CancelRootSitesThreshold,
    #[serde(default)]
    pub(crate) cfg_density: CfgDensityThreshold,
    #[serde(default)]
    pub(crate) dead_exports: DeadExportsThreshold,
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
    pub(crate) smoothing_primitive_sites: SmoothingPrimitiveSitesThreshold,
    #[serde(default)]
    pub(crate) tokio_dep_quarantine: TokioDepQuarantineThreshold,
    #[serde(default)]
    pub(crate) trait_impl_count: TraitImplCountThreshold,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct MultiConstructorThreshold {
    /// Names that are always considered the canonical constructor.
    #[serde(default = "default_canonical_ctor_names")]
    pub(crate) canonical_names: Vec<String>,
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
}

fn default_canonical_ctor_names() -> Vec<String> {
    ["new", "default"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

impl Default for MultiConstructorThreshold {
    fn default() -> Self {
        Self {
            canonical_names: default_canonical_ctor_names(),
            exempt_files: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FieldPassthroughThreshold {
    #[serde(default)]
    pub(crate) exempt_files: Vec<String>,
    /// Types a field may be wrapped in without the wrapper counting as a level
    /// of its own.
    #[serde(default = "default_transparent_wrappers")]
    pub(crate) transparent_wrappers: Vec<String>,
    /// How far a passthrough chain is followed before the check gives up.
    #[serde(default = "default_field_passthrough_max_depth")]
    pub(crate) max_depth: usize,
}

const fn default_field_passthrough_max_depth() -> usize {
    8
}

fn default_transparent_wrappers() -> Vec<String> {
    ["Arc", "Rc", "Box", "RefCell", "Cell", "Mutex", "RwLock"]
        .map(String::from)
        .to_vec()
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct RedundantReexportThreshold {
    /// Sub-checks to run: `explicit_duplicate` (R1) and `associated_type_leak` (R2).
    #[serde(default = "default_redundant_reexport_detect")]
    pub(crate) detect: Vec<String>,
    /// Type names to exempt (canonical without crate prefix, e.g. `FileConfig`).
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
    ["explicit_duplicate", "associated_type_leak"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct WarnThreshold {
    pub(crate) warn: usize,
}

impl Default for WarnThreshold {
    fn default() -> Self {
        Self { warn: 3 }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct GodModuleThreshold {
    /// Per-crate override map: crate-name → custom warn threshold. Lets
    /// app/test/macro crates relax the default without baselining each file.
    #[serde(default)]
    pub(crate) overrides: BTreeMap<String, usize>,
    /// Default warn threshold = number of `pub`/`pub(crate)` items in one
    /// module file that triggers a violation.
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct GodStructThreshold {
    /// Trait names whose impl methods are standard conformance (idiomatic
    /// plumbing), not accreted responsibility — `Drop`, `Default`, `From`,
    /// arithmetic, ordering, IO adapters, ... Matched on the trait's last
    /// path segment. Methods from these impls do not count toward the total;
    /// domain-trait methods still do.
    #[serde(default = "default_std_traits")]
    pub(crate) std_traits: Vec<String>,
    /// Substantial methods per type, aggregated across every `impl` block of
    /// the owning crate. "Substantial" excludes thin forwarders/accessors
    /// (short, branch-free bodies — idiomatic facade plumbing), `#[cfg(test)]`
    /// items, and methods that only satisfy a standard-library / language
    /// trait contract (see `std_traits`). Field count is reported for context
    /// but is owned by `pub_struct_open_fields`, not summed in here — so this
    /// check measures behaviour concentration, not state size or API breadth.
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
    [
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
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct GodTraitThreshold {
    /// Number of method (`fn`) items in a single trait definition.
    pub(crate) warn: usize,
}

impl Default for GodTraitThreshold {
    fn default() -> Self {
        Self { warn: 7 }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FnArgCountThreshold {
    /// Functions with this many arguments (excluding `self`) trigger a warn.
    /// Tighter than clippy's `too_many_arguments` default (7) — used as a
    /// map of the codebase, not an enforced gate.
    pub(crate) warn: usize,
}

impl Default for FnArgCountThreshold {
    fn default() -> Self {
        Self { warn: 5 }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FnCyclomaticThreshold {
    /// Cyclomatic complexity a function may reach; each point above it is one
    /// ratchet unit for that function.
    pub(crate) deny: usize,
}

impl Default for FnCyclomaticThreshold {
    fn default() -> Self {
        Self { deny: 15 }
    }
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ModuleFanOutThreshold {
    /// Per-crate override map: crate-name → custom warn threshold.
    #[serde(default)]
    pub(crate) overrides: BTreeMap<String, usize>,
    /// Default warn threshold = number of distinct intra-crate sibling
    /// modules a single file imports from before being flagged as an
    /// orchestrator candidate.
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

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct NoLibStaticsThreshold {
    /// Crate names exempt from the rule. App / FFI / wasm / xtask / test
    /// support crates legitimately own singletons; lib crates do not.
    /// Project-specific — supplied via config.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DspKernelRoutesThreshold {
    /// Directory containing Criterion benchmarks for routed DSP kernels.
    #[serde(default)]
    pub(crate) bench_dir: String,
    /// Source root of the DSP crate under route control, workspace-relative.
    #[serde(default)]
    pub(crate) crate_src_dir: String,
    /// Enables the consumer's explicitly configured DSP route policy.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Directory owning the central route selection table and helpers.
    #[serde(default)]
    pub(crate) route_dir: String,
    /// Path to the route table file declaring every routed kernel.
    #[serde(default)]
    pub(crate) route_table: String,
    /// Patterns forbidden outside `route_dir` in production code.
    #[serde(default)]
    pub(crate) selection_patterns: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct PlatformLayerHygieneThreshold {
    /// Enables the consumer's explicitly configured platform ownership policy.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Source root whose files this check governs, workspace-relative and
    /// trailing-slashed.
    #[serde(default)]
    pub(crate) root: String,
    /// Files sanctioned to name `std::sync::Arc` directly: the ownership
    /// primitive itself and the wasm shim that has no platform Arc to reach
    /// for.
    #[serde(default)]
    pub(crate) arc_owner_files: Vec<String>,
    /// Sub-directories of the root the check does not read: the backends and
    /// the platform-specific trees whose job is to name the primitives the
    /// rest of the crate must not.
    #[serde(default)]
    pub(crate) excluded_subtrees: Vec<String>,
    /// Sub-paths that implement the abstraction rather than consume it.
    #[serde(default)]
    pub(crate) impl_subtrees: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct CancelRootSitesThreshold {
    /// Relative file paths where minting a fresh cancel root
    /// (`CancelToken::root` / `CancelToken::never`) is sanctioned: consumer-crate
    /// owner tops, FFI bridges, `CancelScope`, and the dedicated sentinel / latch
    /// sites.
    #[serde(default)]
    pub(crate) allowed_files: Vec<String>,
    /// Crates whose production *is* test scaffolding (helpers, mocks). Their
    /// hard-coded `CancelToken::root()` / `CancelToken::never()` calls are
    /// indistinguishable from test fixtures and don't root an orphan tree.
    /// Project-specific — supplied via config.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
    /// Fresh-root minting calls denied outside the allowlist: the owning-master
    /// `CancelToken::root` and the never-cancelled sentinel
    /// `CancelToken::never`. Both root a new cancel tree; `.child()` — the
    /// sanctioned derivation — is not one of these.
    #[serde(default)]
    pub(crate) patterns: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct SmoothingPrimitiveSitesThreshold {
    #[serde(default)]
    pub(crate) allowed_files: Vec<String>,
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
    #[serde(default)]
    pub(crate) patterns: Vec<String>,
}

/// Files allowed to name firewheel's DSP helpers directly, and the helper
/// modules the facade owns.
#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FirewheelDspFacadeThreshold {
    #[serde(default)]
    pub(crate) allowed_files: Vec<String>,
    #[serde(default)]
    pub(crate) modules: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct FacadePoolOwnerThreshold {
    /// Crates whose dual pool ownership is never flagged: the facade owns the
    /// pool crate it re-exports, so it names both by design.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct TokioDepQuarantineThreshold {
    /// Crates whose *production* tokio coupling is not yet migrated to the
    /// platform re-exports (W6 quarantine debt). Entries here are tracked work
    /// to remove, not a standing exemption — adding a NEW crate with direct
    /// production tokio still fails the gate.
    #[serde(default)]
    pub(crate) allowed_crates: Vec<String>,
    /// Crates whose direct tokio dependency is never flagged: the
    /// workspace-hack feature-unification shim (must name every transitive
    /// dep) and the test-support crates (their tokio is test scaffolding).
    /// Project-specific — supplied via config.
    #[serde(default)]
    pub(crate) exempt_crates: Vec<String>,
    /// Crate names quarantined: a *production* (non-dev, non-build) dependency
    /// on any of these is forbidden outside the platform owner / exemptions.
    #[serde(default)]
    pub(crate) quarantined: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct DeadExportsThreshold {
    /// Symbol names that are never flagged (e.g. FFI entry points the scanner
    /// cannot see called from non-Rust callers).
    #[serde(default)]
    pub(crate) exempt: Vec<String>,
    /// Attribute path segments that mark a definition as an external entry
    /// point with no in-tree Rust caller (`no_mangle`, `wasm_bindgen`, ...).
    /// Configured in `.config/arch/thresholds.toml` (`[dead_exports]`).
    #[serde(default)]
    pub(crate) export_attrs: Vec<String>,
    /// Workspace-relative path fragments whose definitions `--fix` must never
    /// auto-delete: platform-gated module directories (e.g. `android/`) whose
    /// callers live in build configurations or non-Rust code this scan cannot
    /// see. Reporting still flags them; only autofix is held back.
    #[serde(default)]
    pub(crate) fix_protect_paths: Vec<String>,
    /// Crates skipped entirely (neither defs collected nor refs counted):
    /// build tooling and workspace-hack shims. Configured in
    /// `.config/arch/thresholds.toml` (`[dead_exports]`).
    #[serde(default)]
    pub(crate) ignore_crates: Vec<String>,
    /// Definition kinds to evaluate: `fn`, `method`, `const`, `static`,
    /// `type`, `struct`, `enum`, `trait`.
    #[serde(default = "default_dead_exports_kinds")]
    pub(crate) kinds: Vec<String>,
    /// Crates treated as test-only scaffolding (integration harness, test-util
    /// and test-macro crates). Any reference originating in one of these counts
    /// as a test reference. Configured in
    /// `.config/arch/thresholds.toml` (`[dead_exports]`).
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
    [
        "fn", "method", "const", "static", "type", "struct", "enum", "trait",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct GenericParamCountThreshold {
    /// Items with this many generic params (type+lifetime+const) trigger a warn.
    pub(crate) warn_params: usize,
    /// Items with this many where-clause predicates trigger a warn.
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct TraitImplCountThreshold {
    /// Number of `impl Trait for X` blocks targeting one local type
    /// (per file, since the AST view is per-file). High count → god-type
    /// implementing too many roles.
    pub(crate) warn: usize,
}

impl Default for TraitImplCountThreshold {
    fn default() -> Self {
        Self { warn: 6 }
    }
}

fn default_shared_state_patterns() -> Vec<String> {
    vec![
        "Arc<Mutex<".to_string(),
        "Arc<RwLock<".to_string(),
        "Arc<parking_lot::Mutex<".to_string(),
        "Arc<parking_lot::RwLock<".to_string(),
        "Arc<tokio::sync::Mutex<".to_string(),
        "Arc<tokio::sync::RwLock<".to_string(),
    ]
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct SingleImplSizeThreshold {
    /// Hard threshold: deny at this many lines.
    pub(crate) deny_lines: usize,
    /// Soft threshold: warn at this many lines spanned by a single `impl`
    /// block (own or trait impl).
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

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct SingleWordFilenamesThreshold {
    /// `warn` (track via baseline) or `deny` (fail on new offenders) or `off`.
    pub(crate) severity: AccessorSeverity,
    /// Filenames that always pass regardless of word count
    /// (`mod.rs`, `lib.rs`, `main.rs`, `build.rs`).
    pub(crate) exempt_filenames: Vec<String>,
    /// Glob patterns of paths to skip entirely (e.g. `**/tests/**`).
    #[serde(default)]
    pub(crate) exempt_globs: Vec<String>,
    /// Maximum number of `_`-separated tokens in the filename stem.
    /// Default 1 = filenames must be a single word (`peer.rs`, `source.rs`).
    /// `stream_type.rs` has 2 tokens; `a_b_c.rs` has 3.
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
    ["mod.rs", "lib.rs", "main.rs", "build.rs"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct RedundantAccessorsThreshold {
    pub(crate) p1_severity: AccessorSeverity,
    pub(crate) p2_severity: AccessorSeverity,
    pub(crate) p3_severity: AccessorSeverity,
    pub(crate) p4_severity: AccessorSeverity,
    /// 0-arg methods that expose internal data (`as_ref`, `as_str`, `lock`,
    /// `borrow`, `read`, ...). The receiver chain is treated as the data path.
    /// `_mut` variants (`as_mut`, `borrow_mut`, `deref_mut`, `get_mut`,
    /// `write`) are emitted with `RefMut` access kind.
    #[serde(default = "kithara_devtools_ratchet::parse::default_expose_methods")]
    pub(crate) expose_methods: Vec<String>,
    /// Types whose presence in a return type signals interior mutability
    /// (`AtomicU32`, `Mutex`, `RwLock`, ...). Detection recurses into generic
    /// arguments, so `Arc<AtomicUsize>` / `Option<&Mutex<T>>` are caught.
    #[serde(default = "default_mutable_handle_types")]
    pub(crate) mutable_handle_types: Vec<String>,
    /// Single-arg constructor calls treated as transparent over their argument
    /// (`Some(&self.x)`, `Box::new(...)`, `Cow::Borrowed(...)`, `Arc::new(...)`,
    /// ...). Patterns are matched as plain (`Some`) or path suffix (`Box::new`).
    #[serde(default = "kithara_devtools_ratchet::parse::default_wrapper_ctors")]
    pub(crate) wrapper_ctors: Vec<String>,
    /// Method names that mutate when applied to `self.<field>`: `store`, `set`,
    /// `swap`, `fetch_add`, ... Used by P3 to find a setter that targets the
    /// same field as a `*_handle()` getter.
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
            wrapper_ctors: kithara_devtools_ratchet::parse::default_wrapper_ctors(),
            expose_methods: kithara_devtools_ratchet::parse::default_expose_methods(),
        }
    }
}

fn default_mutable_handle_types() -> Vec<String> {
    [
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
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

fn default_writer_methods() -> Vec<String> {
    [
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
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct MixedEntitiesThreshold {
    /// Files with this many sizable types → deny.
    pub(crate) deny: usize,
    /// A type is "sizable" if its `impl` surface has at least this many `fn`s
    /// across `impl X` and `impl Trait for X` blocks combined.
    pub(crate) min_fns_per_type: usize,
    /// A type also counts as "sizable" if it has at least this many `impl`
    /// blocks (own + trait impls). Catches structural types whose surface is
    /// spread across many trait implementations rather than methods.
    pub(crate) min_impl_blocks: usize,
    /// Files with this many sizable types → warn.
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

#[derive(Debug, Default, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ModuleLayersConfig {
    #[serde(default, rename = "crate")]
    pub(crate) crates: Vec<CrateLayers>,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct CrateLayers {
    pub(crate) name: String,
    #[serde(default, rename = "layer")]
    pub(crate) layers: Vec<ModuleLayer>,
}

#[derive(Debug, Deserialize, Clone, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct ModuleLayer {
    pub(crate) name: String,
    pub(crate) paths: Vec<String>,
    pub(crate) index: u32,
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
