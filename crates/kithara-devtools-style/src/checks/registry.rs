pub(crate) use kithara_devtools_ratchet::Check;

use super::{
    super::config::StyleConfig, comment_hygiene, const_locality, dead_doc_refs,
    declaration_spacing, doc_examples, doc_size, doc_staleness, doc_ste, non_english_text,
    platform_cfg, qualified_path_depth, readme_shape, split_module, struct_field_order,
    struct_init_order, test_cfg, thin_module_dir, trait_item_order,
};

pub(crate) type Context<'a> = kithara_devtools_ratchet::CheckContext<'a, StyleConfig>;
pub(crate) type Fixer = kithara_devtools_ratchet::Fixer<StyleConfig>;

pub(crate) fn registry<'a>() -> Vec<Box<dyn Check<StyleConfig> + 'a>> {
    vec![
        Box::new(comment_hygiene::CommentHygiene),
        Box::new(const_locality::ConstLocality),
        Box::new(dead_doc_refs::DeadDocRefs),
        Box::new(declaration_spacing::DeclarationSpacing),
        Box::new(doc_examples::DocExamples),
        Box::new(doc_size::DocSize),
        Box::new(doc_staleness::DocStaleness),
        Box::new(doc_ste::DocSte),
        Box::new(non_english_text::NonEnglishText),
        Box::new(platform_cfg::PlatformCfg),
        Box::new(qualified_path_depth::QualifiedPathDepth),
        Box::new(readme_shape::ReadmeShape),
        Box::new(split_module::SplitModule),
        Box::new(struct_field_order::StructFieldOrder),
        Box::new(trait_item_order::TraitItemOrder),
        Box::new(struct_init_order::StructInitOrder),
        Box::new(test_cfg::TestCfg),
        Box::new(thin_module_dir::ThinModuleDir),
    ]
}

#[cfg(test)]
mod autofix_tests {
    use kithara_devtools_ratchet::Namespace;

    use super::registry;

    #[test]
    fn registered_checks_offer_autofix_exactly_when_fixable() {
        let checks = registry();
        assert!(checks.iter().any(|check| check.is_fixable()));
        assert!(checks.iter().any(|check| !check.is_fixable()));
        for check in checks {
            assert_eq!(
                check.autofix_hint(Namespace::Style).is_some(),
                check.is_fixable(),
                "{}",
                check.id()
            );
        }
    }
}
