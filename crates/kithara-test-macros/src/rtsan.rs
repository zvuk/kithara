use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{ItemFn, parse_macro_input};

/// Expand `#[kithara::rtsan_forbid_blocking]`.
///
/// Forbids blocking in a function (and everything it calls) by marking it a
/// `RealtimeSanitizer`-checked entry point. Both backends are emitted and the
/// compiler selects one: the instrumented backend takes the mark from the
/// `sanitize(realtime = "nonblocking")` attribute, the standalone backend from
/// the [`kithara_test_utils::rtsan::realtime_scope`] guard around the body.
/// Whichever is not selected is a zero-cost ZST, and off `rtsan` both are, so
/// the function stays byte-identical to the original.
pub(crate) fn expand_forbid_blocking(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as ItemFn);
    wrap_fn(
        &input,
        &quote!(#[cfg_attr(all(rtsan, not(rtsan_standalone)), sanitize(realtime = "nonblocking"))]),
        &quote!(let __rtsan_realtime = ::kithara_test_utils::rtsan::realtime_scope();),
    )
    .into()
}

/// Expand `#[kithara::rtsan_allow_blocking]`.
///
/// Allows blocking inside an otherwise-`forbid_blocking` context by wrapping
/// the function body in a [`kithara_test_utils::rtsan::permit`] guard, which
/// suspends `RealtimeSanitizer`'s blocking-checks for the whole call (reentrant:
/// nested guards only toggle the runtime at the outermost level). Used to carve
/// a genuinely-unavoidable blocking call (decode, deferred free, idle park, …)
/// out of the checked path. Off `rtsan` the guard is a zero-cost ZST and the
/// function is byte-identical to the original.
pub(crate) fn expand_allow_blocking(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as ItemFn);
    wrap_fn(
        &input,
        &TokenStream2::new(),
        &quote!(let __rtsan_permit = ::kithara_test_utils::rtsan::permit();),
    )
    .into()
}

fn wrap_fn(input: &ItemFn, leading_attrs: &TokenStream2, guard: &TokenStream2) -> TokenStream2 {
    let attrs = &input.attrs;
    let vis = &input.vis;
    let sig = &input.sig;
    let block = &input.block;
    quote! {
        #leading_attrs
        #(#attrs)*
        #vis #sig {
            #guard
            #block
        }
    }
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use syn::parse_quote;

    use super::wrap_fn;

    #[test]
    fn wraps_body_with_leading_attrs_and_guard() {
        let input = parse_quote! {
            #[inline]
            fn sample() {
                work();
            }
        };
        let expanded = wrap_fn(&input, &quote!(#[cfg(test)]), &quote!(let __guard = ();));
        let text = expanded.to_string();
        assert!(text.contains("cfg"));
        assert!(text.contains("__guard"));
        assert!(text.contains("work"));
        assert!(text.contains("inline"));
    }

    #[test]
    fn preserve_signature_visibility() {
        let input = parse_quote! {
            pub(crate) async fn run(x: u8) -> u8 { x }
        };
        let expanded = wrap_fn(&input, &quote!(), &quote!(let _g = ();));
        let text = expanded.to_string();
        assert!(text.contains("pub (crate)"));
        assert!(text.contains("async"));
        assert!(text.contains("run"));
    }
}
