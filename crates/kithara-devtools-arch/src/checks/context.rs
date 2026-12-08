pub(crate) use kithara_devtools_ratchet::Check;

use super::{
    super::config::ArchConfig, arc_clone_hotspots, args_wrapper_struct, build_script_hygiene,
    cancel_root_sites, canonical_types, cfg_density, dead_exports, dep_boundaries, dep_quarantine,
    direction, dsp_kernel_routes, duplicate_error_enums, facade_pool_owner, field_always_constant,
    field_always_equals_other_field, field_passthrough, file_density, file_size,
    firewheel_dsp_facade, flat_directory, fn_arg_count, fn_cyclomatic, forbidden_sites,
    generic_param_count, god_module, god_struct, god_trait, max_nesting, mixed_entities,
    module_fan_out, module_layers, multi_constructor, no_lib_statics, platform_layer_hygiene,
    pub_struct_open_fields, readme_presence, redundant_accessors, redundant_reexport, shared_state,
    single_impl_size, single_word_filenames, smoothing_primitive_sites, stray_rs_files,
    tokio_dep_quarantine, trait_impl_count,
};

pub(crate) type Context<'a> = kithara_devtools_ratchet::CheckContext<'a, ArchConfig>;
pub(crate) type Fixer = kithara_devtools_ratchet::Fixer<ArchConfig>;

pub(crate) fn registry<'a>() -> Vec<Box<dyn Check<ArchConfig> + 'a>> {
    vec![
        Box::new(dep_quarantine::DepQuarantine),
        Box::new(dep_boundaries::DepBoundaries),
        Box::new(forbidden_sites::ForbiddenSites),
        Box::new(build_script_hygiene::BuildScriptHygiene),
        Box::new(cancel_root_sites::CancelRootSites),
        Box::new(smoothing_primitive_sites::SmoothingPrimitiveSites),
        Box::new(firewheel_dsp_facade::FirewheelDspFacade),
        Box::new(platform_layer_hygiene::PlatformLayerHygiene),
        Box::new(tokio_dep_quarantine::TokioDepQuarantine),
        Box::new(facade_pool_owner::FacadePoolOwner),
        Box::new(cfg_density::CfgDensity),
        Box::new(dead_exports::DeadExports),
        Box::new(direction::Direction),
        Box::new(args_wrapper_struct::ArgsWrapperStruct),
        Box::new(canonical_types::CanonicalTypes),
        Box::new(arc_clone_hotspots::ArcCloneHotspots),
        Box::new(fn_arg_count::FnArgCount),
        Box::new(fn_cyclomatic::FnCyclomatic),
        Box::new(generic_param_count::GenericParamCount),
        Box::new(god_module::GodModule),
        Box::new(god_struct::GodStruct),
        Box::new(god_trait::GodTrait),
        Box::new(module_fan_out::ModuleFanOut),
        Box::new(multi_constructor::MultiConstructor),
        Box::new(no_lib_statics::NoLibStatics),
        Box::new(pub_struct_open_fields::PubStructOpenFields),
        Box::new(trait_impl_count::TraitImplCount),
        Box::new(duplicate_error_enums::DuplicateErrorEnums),
        Box::new(field_always_constant::FieldAlwaysConstant),
        Box::new(field_always_equals_other_field::FieldAlwaysEqualsOtherField),
        Box::new(field_passthrough::FieldPassthrough),
        Box::new(stray_rs_files::StrayRsFiles),
        Box::new(file_size::FileSize),
        Box::new(flat_directory::FlatDirectory),
        Box::new(shared_state::SharedState),
        Box::new(max_nesting::MaxNesting),
        Box::new(readme_presence::ReadmePresence),
        Box::new(file_density::FileDensity),
        Box::new(mixed_entities::MixedEntities),
        Box::new(redundant_accessors::RedundantAccessors),
        Box::new(redundant_reexport::RedundantReexport),
        Box::new(single_impl_size::SingleImplSize),
        Box::new(single_word_filenames::SingleWordFilenames),
        Box::new(module_layers::ModuleLayers),
        Box::new(dsp_kernel_routes::DspKernelRoutes),
    ]
}

#[cfg(test)]
mod autofix_tests {
    use kithara_devtools_ratchet::violation::{Report, Violation};

    use super::registry;

    #[test]
    fn registered_checks_offer_autofix_exactly_when_fixable() {
        let mut fixable = 0;
        let mut readonly = 0;
        for check in registry() {
            let can_fix = check.is_fixable();
            if can_fix {
                fixable += 1;
            } else {
                readonly += 1;
            }
            let mut report = Report::default();
            report.extend_with_autofix(
                [
                    Violation::warn(check.id(), "warning.rs", "warning"),
                    Violation::deny(check.id(), "error.rs", "error"),
                ],
                check
                    .autofix_hint(kithara_devtools_ratchet::Namespace::Arch)
                    .as_deref(),
            );
            assert!(
                report
                    .violations
                    .iter()
                    .all(|finding| finding.autofix.is_some() == can_fix),
                "{}",
                check.id()
            );
            assert_eq!(report.warn_count(), 1);
            assert_eq!(report.deny_count(), 1);
        }
        assert!(fixable > 0);
        assert!(readonly > 0);
    }
}
