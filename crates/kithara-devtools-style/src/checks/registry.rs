use std::path::Path;

use anyhow::Result;
use cargo_metadata::Metadata;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{fix::FixOutcome, report, scan::Scan, violation::Violation};

use super::{
    super::config::StyleConfig, comment_hygiene, const_locality, dead_doc_refs,
    declaration_spacing, doc_examples, doc_size, doc_staleness, non_english_text,
    qualified_path_depth, readme_shape, split_module, struct_field_order, struct_init_order,
    thin_module_dir, trait_item_order,
};

pub(crate) struct Context<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) metadata: &'a Metadata,
    pub(crate) scan: &'a Scan,
    pub(crate) scope: &'a Scope,
    pub(crate) config: &'a StyleConfig,
}

pub(crate) type Fixer = fn(&Context<'_>) -> Result<FixOutcome>;

pub(crate) trait Check: Sync {
    fn autofix_hint(&self) -> Option<String> {
        self.fixer()
            .map(|_| report::autofix_command("style", self.id(), &["--fix"]))
    }
    /// The executable rewrite, also used to determine repair guidance.
    fn fixer(&self) -> Option<Fixer> {
        None
    }
    fn id(&self) -> &'static str;
    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>>;

    fn uses_global_lint_excludes(&self) -> bool {
        true
    }
}

pub(crate) fn registry() -> Vec<Box<dyn Check>> {
    vec![
        Box::new(comment_hygiene::CommentHygiene),
        Box::new(const_locality::ConstLocality),
        Box::new(dead_doc_refs::DeadDocRefs),
        Box::new(declaration_spacing::DeclarationSpacing),
        Box::new(doc_examples::DocExamples),
        Box::new(doc_size::DocSize),
        Box::new(doc_staleness::DocStaleness),
        Box::new(non_english_text::NonEnglishText),
        Box::new(qualified_path_depth::QualifiedPathDepth),
        Box::new(readme_shape::ReadmeShape),
        Box::new(split_module::SplitModule),
        Box::new(struct_field_order::StructFieldOrder),
        Box::new(trait_item_order::TraitItemOrder),
        Box::new(struct_init_order::StructInitOrder),
        Box::new(thin_module_dir::ThinModuleDir),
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
            let can_fix = check.fixer().is_some();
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
                check.autofix_hint().as_deref(),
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
