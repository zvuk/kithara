use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::{Ident, ItemTrait, parse2};

fn to_snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Expand `#[kithara::mock(...)]` into a `cfg`-gated module holding
/// `#[unimock]` and the trait, re-exporting all generated items with `pub use`.
///
/// The module wrap is required because `unimock` emits siblings (`impl Trait
/// for Unimock` and the mock API) at the trait's scope. Inner `#![...]`
/// attributes propagate to those siblings; outer `#[cfg_attr(... allow(...))]`
/// attributes do not. Without this wrap, lints from generated code (such as
/// `clippy::semicolon_if_nothing_returned` on `-> ()` bodies) would leak to
/// callers.
pub(crate) fn expand(args: TokenStream, item: TokenStream) -> TokenStream {
    let args2: TokenStream2 = args.into();
    let item2: TokenStream2 = item.into();

    let trait_name = parse2::<ItemTrait>(item2.clone()).map_or_else(
        |_| Ident::new("__kithara_mock_trait", Span::call_site()),
        |t| t.ident,
    );
    let mod_ident = Ident::new(
        &format!("__kithara_mock_{}", to_snake_case(&trait_name.to_string())),
        trait_name.span(),
    );

    quote! {
        #[cfg(any(test, feature = "mock"))]
        #[doc(hidden)]
        mod #mod_ident {
            #![allow(
                clippy::ignored_unit_patterns,
                clippy::allow_attributes,
                clippy::needless_lifetimes,
                clippy::redundant_pub_crate,
                clippy::needless_pass_by_value,
                clippy::redundant_closure_for_method_calls,
                clippy::semicolon_if_nothing_returned,
                clippy::too_many_arguments,
                clippy::elidable_lifetime_names,
                dead_code
            )]
            use super::*;
            #[::unimock::unimock(#args2)]
            #item2
        }

        #[cfg(any(test, feature = "mock"))]
        pub use #mod_ident::*;

        #[cfg(not(any(test, feature = "mock")))]
        #item2
    }
    .into()
}
