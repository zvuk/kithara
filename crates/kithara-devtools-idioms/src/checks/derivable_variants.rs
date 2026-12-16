use super::{derivable_support, runner::define_derivable_check};

pub(crate) struct DerivableVariants;

define_derivable_check!(
    DerivableVariants,
    derivable_variants,
    check_source,
    |name| format!("enum/list macro {name}: use #[derive(kithara_derive::Variants)]")
);

fn check_source(file: &syn::File) -> Vec<(String, usize)> {
    derivable_support::collect_named_macros(file, |tokens| {
        tokens.contains("enum") && tokens.contains("const ALL")
    })
}

#[cfg(test)]
mod tests {
    fn check_source(source: &str) -> Vec<(String, usize)> {
        super::super::runner::parsed_findings(source, super::check_source)
    }

    #[test]
    fn reports_one_list_for_an_enum_and_all() {
        assert_eq!(check_source("macro_rules! values { ($($v:ident),*) => { enum Value { $($v),* } impl Value { const ALL: &'static [Self] = &[$(Self::$v),*]; } } }").len(), 1);
    }

    #[test]
    fn ignores_cross_schema_macros() {
        assert!(
            check_source(
                "macro_rules! values { ($($v:ident),*) => { struct Doc { $($v: String),* } } }"
            )
            .is_empty()
        );
    }

    #[test]
    fn reports_a_macro_in_a_test_module() {
        assert_eq!(check_source("#[cfg(test)] mod tests { macro_rules! values { ($($v:ident),*) => { enum Value { $($v),* } impl Value { const ALL: &'static [Self] = &[$(Self::$v),*]; } } } }").len(), 1);
    }
}
