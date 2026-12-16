use super::{derivable_support, runner::define_derivable_check};

pub(crate) struct DerivableEnumStr;

define_derivable_check!(
    DerivableEnumStr,
    derivable_enum_str,
    check_source,
    |name| format!("enum vocabulary macro {name}: use #[derive(kithara_derive::EnumStr)]")
);

fn check_source(file: &syn::File) -> Vec<(String, usize)> {
    derivable_support::collect_named_macros(file, |tokens| {
        tokens.contains("const")
            && tokens.contains("fn")
            && tokens.contains("match")
            && tokens.contains("stringify")
    })
}

#[cfg(test)]
mod tests {
    fn check_source(source: &str) -> Vec<(String, usize)> {
        super::super::runner::parsed_findings(source, super::check_source)
    }

    #[test]
    fn reports_parallel_names_and_match() {
        assert_eq!(check_source("macro_rules! names { ($($v:ident),*) => { impl Value { const ALL: &'static [&'static str] = &[$(stringify!($v)),*]; fn name(&self) -> &'static str { match self { $(Self::$v => stringify!($v)),* } } } } }").len(), 1);
    }

    #[test]
    fn ignores_a_semantic_match_macro() {
        assert!(
            check_source("macro_rules! map { ($v:expr) => { match $v { 0 => 1, _ => 2 } } }")
                .is_empty()
        );
    }

    #[test]
    fn reports_a_macro_in_a_test_module() {
        assert_eq!(check_source("#[cfg(test)] mod tests { macro_rules! names { ($($v:ident),*) => { impl Value { const ALL: &'static [&'static str] = &[$(stringify!($v)),*]; fn name(&self) -> &'static str { match self { $(Self::$v => stringify!($v)),* } } } } } }").len(), 1);
    }
}
