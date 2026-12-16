use quote::ToTokens;
use syn::{Attribute, visit, visit::Visit};

use super::runner::define_derivable_check;

pub(crate) struct DerivablePatch;

define_derivable_check!(DerivablePatch, derivable_patch, check_source, |_| {
    "verbose humantime patch attribute: use #[patch(humantime)]".to_owned()
});

fn check_source(file: &syn::File) -> Vec<(String, usize)> {
    let mut visitor = PatchVisitor::default();
    visitor.visit_file(file);
    visitor
        .findings
        .into_iter()
        .map(|line| (String::new(), line))
        .collect()
}

#[derive(Default)]
struct PatchVisitor {
    findings: Vec<usize>,
}

impl<'ast> Visit<'ast> for PatchVisitor {
    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        const VERBOSE_HUMANTIME: &str =
            "patch (attribute (serde (with = \"kithara_config::duration::option\")))";

        if attribute.meta.to_token_stream().to_string() == VERBOSE_HUMANTIME {
            self.findings.push(attribute.pound_token.span.start().line);
        }
        visit::visit_attribute(self, attribute);
    }
}

#[cfg(test)]
mod tests {
    fn check_source(source: &str) -> Vec<(String, usize)> {
        super::super::runner::parsed_findings(source, super::check_source)
    }

    #[test]
    fn reports_verbose_humantime_attribute() {
        assert_eq!(check_source("struct C { #[patch(attribute(serde(with = \"kithara_config::duration::option\")))] timeout: Duration }").len(), 1);
    }

    #[test]
    fn ignores_other_forwarded_attributes() {
        assert!(
            check_source(
                "struct C { #[patch(attribute(serde(rename = \"wait\")))] timeout: Duration }"
            )
            .is_empty()
        );
    }
}
