#![allow(
    clippy::option_if_let_else,
    reason = "match is more readable for format_ident! case names"
)]

use kithara_test_args::CaseArgs;
use quote::format_ident;
use syn::{Attribute, Ident, Meta, parse_quote};

pub(crate) struct Case {
    pub(crate) name: Option<Ident>,
    /// Declaration position; numbers an unnamed case.
    pub(crate) index: usize,
    pub(crate) args: CaseArgs,
}

impl Case {
    /// Attributes the case options add to its emitted test.
    pub(crate) fn attributes(&self) -> Vec<Attribute> {
        let mut attributes = Vec::new();
        if let Some(feature) = self.args.feature() {
            attributes.push(parse_quote!(#[cfg(feature = #feature)]));
        }
        if let Some(condition) = self.args.cfg() {
            attributes.push(parse_quote!(#[cfg(#condition)]));
        }
        if let Some((condition, reason)) = self.args.ignore() {
            let ignore: Meta = parse_quote!(cfg_attr(#condition, ignore = #reason));
            attributes.push(parse_quote!(#[#ignore]));
        }
        attributes
    }
}

pub(crate) fn is_case_attr(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .first()
        .is_some_and(|s| s.ident == "case")
}

pub(crate) fn extract_cases(attrs: &[Attribute]) -> syn::Result<Vec<Case>> {
    let mut cases = Vec::new();
    for (index, attr) in attrs.iter().filter(|a| is_case_attr(a)).enumerate() {
        let path = attr.path();
        let name = if path.segments.len() > 1 {
            path.segments.last().map(|s| s.ident.clone())
        } else {
            None
        };
        let args = if let Meta::List(list) = &attr.meta {
            list.parse_args()?
        } else {
            CaseArgs::default()
        };
        cases.push(Case { name, index, args });
    }
    Ok(cases)
}

/// Case-name convention: `{fn_name}_{case.name}` or `{fn_name}_case_{index+1}`.
pub(crate) fn case_ident(fn_name: &Ident, case: &Case) -> Ident {
    match &case.name {
        Some(name) => format_ident!("{}_{}", fn_name, name),
        None => format_ident!("{}_case_{}", fn_name, case.index + 1),
    }
}
