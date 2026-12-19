use proc_macro::TokenStream;
use quote::quote;
use syn::{ItemFn, parse_macro_input};

/// Expand `#[kithara::rtsan_forbid_blocking]`.
///
/// Forbids blocking in a function (and everything it calls) by marking it a
/// `RealtimeSanitizer`-checked entry point. Both backends are emitted.
/// The compiler selects `sanitize(realtime = "nonblocking")` for instrumented
/// builds, or [`kithara_test_utils::rtsan::realtime_scope`] for standalone.
/// Whichever is not selected is a zero-cost ZST, and off `rtsan` both are, so
/// the function stays byte-identical to the original.
pub(crate) fn expand_forbid_blocking(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as ItemFn);
    let attrs = &input.attrs;
    let vis = &input.vis;
    let sig = &input.sig;
    let block = &input.block;
    quote! {
        #[cfg_attr(all(rtsan, not(rtsan_standalone)), sanitize(realtime = "nonblocking"))]
        #(#attrs)*
        #vis #sig {
            let __rtsan_realtime = ::kithara_test_utils::rtsan::realtime_scope();
            #block
        }
    }
    .into()
}

/// Expand `#[kithara::rtsan_allow_blocking]`.
///
/// Allows blocking inside a `forbid_blocking` context by wrapping the body in
/// [`kithara_test_utils::rtsan::permit`]. This suspends `RealtimeSanitizer`
/// blocking checks for the call; nested guards toggle only at the outer level.
/// Use it for unavoidable blocking calls (decode, deferred free, idle park).
/// Off `rtsan`, the guard is a ZST and the function stays byte-identical.
pub(crate) fn expand_allow_blocking(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as ItemFn);
    let attrs = &input.attrs;
    let vis = &input.vis;
    let sig = &input.sig;
    let block = &input.block;
    quote! {
        #(#attrs)*
        #vis #sig {
            let __rtsan_permit = ::kithara_test_utils::rtsan::permit();
            #block
        }
    }
    .into()
}
