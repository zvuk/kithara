//! Shared derive helpers used by multiple attribute expanders.

#[cfg(any(test, feature = "config", feature = "patch"))]
use syn::Attribute;
#[cfg(any(
    test,
    feature = "config",
    feature = "enum-str",
    feature = "patch",
    feature = "pool",
    feature = "skin-walk",
    feature = "variants",
))]
use syn::{Data, DeriveInput, Error, Result};
#[cfg(any(test, feature = "enum-str", feature = "variants"))]
use syn::{DataEnum, Generics, Ident};
#[cfg(any(
    test,
    feature = "config",
    feature = "patch",
    feature = "pool",
    feature = "skin-walk",
))]
use syn::{Field, Fields, Token, punctuated::Punctuated};

/// `doc` and `cfg` attributes carried onto items generated from a field.
#[cfg(any(test, feature = "config", feature = "patch"))]
pub(crate) fn doc_and_cfg(attributes: &[Attribute]) -> Vec<&Attribute> {
    attributes
        .iter()
        .filter(|attr| attr.path().is_ident("doc") || attr.path().is_ident("cfg"))
        .collect()
}

/// Named fields of a struct derive input, with caller-owned refuse messages.
#[cfg(any(
    test,
    feature = "config",
    feature = "patch",
    feature = "pool",
    feature = "skin-walk",
))]
pub(crate) fn named_struct_fields(
    input: &DeriveInput,
    on_struct: Error,
    on_fields: Error,
) -> Result<&Punctuated<Field, Token![,]>> {
    let Data::Struct(data) = &input.data else {
        return Err(on_struct);
    };
    let Fields::Named(named) = &data.fields else {
        return Err(on_fields);
    };
    Ok(&named.named)
}

/// Enum body of a derive input, refusing every other shape with `message`.
#[cfg(any(test, feature = "enum-str", feature = "variants"))]
pub(crate) fn require_enum(
    input: DeriveInput,
    message: &str,
) -> Result<(Ident, Generics, DataEnum)> {
    let Data::Enum(data) = input.data else {
        return Err(Error::new_spanned(input.ident, message));
    };
    Ok((input.ident, input.generics, data))
}

#[cfg(any(
    feature = "control",
    feature = "control-painter",
    feature = "patch",
    feature = "phase",
    feature = "ranged",
    feature = "skin-walk",
))]
macro_rules! expand_derive {
    ($derive:path) => {
        pub(crate) fn expand(input: ::proc_macro::TokenStream) -> ::proc_macro::TokenStream {
            let input = ::syn::parse_macro_input!(input as ::syn::DeriveInput);
            $derive(&input)
                .unwrap_or_else(::syn::Error::into_compile_error)
                .into()
        }
    };
}

#[cfg(any(
    feature = "control",
    feature = "control-painter",
    feature = "patch",
    feature = "phase",
    feature = "ranged",
    feature = "skin-walk",
))]
pub(crate) use expand_derive;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use syn::{DeriveInput, Error, parse_quote};

    use super::{doc_and_cfg, named_struct_fields, require_enum};

    #[kithara::test(native)]
    fn doc_and_cfg_keeps_only_surface_attributes() {
        let input: DeriveInput = parse_quote! {
            struct Sample {
                #[doc = "kept"]
                #[cfg(feature = "x")]
                #[serde(default)]
                value: u8,
            }
        };
        let field = &input.data;
        let syn::Data::Struct(data) = field else {
            panic!("expected struct");
        };
        let syn::Fields::Named(fields) = &data.fields else {
            panic!("expected named fields");
        };
        let attrs = doc_and_cfg(&fields.named[0].attrs);
        assert_eq!(attrs.len(), 2);
        assert!(
            attrs
                .iter()
                .all(|attr| { attr.path().is_ident("doc") || attr.path().is_ident("cfg") })
        );
    }

    #[kithara::test(native)]
    fn named_struct_fields_refuses_enums_with_caller_error() {
        let input: DeriveInput = parse_quote! { enum Value { A } };
        let error = named_struct_fields(
            &input,
            Error::new_spanned(&input.ident, "need struct"),
            Error::new_spanned(&input.ident, "need named"),
        )
        .expect_err("enums are refused");
        assert!(error.to_string().contains("need struct"));
    }

    #[kithara::test(native)]
    fn require_enum_keeps_unit_variants() {
        let input: DeriveInput = parse_quote! {
            enum Value {
                A,
                B,
            }
        };
        let (name, _, data) = require_enum(input, "need enum").expect("enum");
        assert_eq!(name, "Value");
        assert_eq!(data.variants.len(), 2);
    }
}
