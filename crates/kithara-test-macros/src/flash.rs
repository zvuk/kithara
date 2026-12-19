use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Error, Ident, ItemFn, LitBool, parse_macro_input, parse_quote};

/// Argument of `#[kithara::flash(..)]`: a dynamic-flash mode flip, or a
/// real-I/O bracket.
enum Mode {
    /// `flash` / `flash(true)` / `flash(false)` - dynamic flash guard.
    Dynamic(bool),
    /// `flash(io)` - the fn body is ONE real I/O operation in flight
    /// ([`kithara_platform::flash::real_io`]).
    Io,
}

/// Expand `#[kithara::flash]` (`true` default, `false`, or `io`).
///
/// `true`/`false` propagate flash dynamically with a thread-local state.
/// Sync fns use [`kithara_platform::flash::enter_dynamic`]; async fns use
/// [`kithara_platform::flash::dynamic`] across `.await`.
/// `#[kithara::flash(false)]` marks a real region inside a flash callstack.
///
/// `io` paces the virtual clock to real time with
/// [`kithara_platform::flash::real_io`] as global engine state. One RAII guard
/// covers sync and async fns until completion, cancellation, or unwind.
/// Do NOT use on `#[async_trait]` methods; annotate the inner async fn.
/// Off the `flash` feature, all three modes compile away as no-ops.
pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_with_flash_path(attr, item, &quote!(::kithara_platform::flash))
}

/// Variant reached through `kithara_test_utils::kithara`, whose generated paths
/// resolve through the `kithara_platform` re-export of that crate.
pub(crate) fn expand_test_utils(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_with_flash_path(
        attr,
        item,
        &quote!(::kithara_test_utils::kithara_platform::flash),
    )
}

fn expand_with_flash_path(
    attr: TokenStream,
    item: TokenStream,
    flash_path: &TokenStream2,
) -> TokenStream {
    let mode = if attr.is_empty() {
        Mode::Dynamic(true)
    } else if let Ok(b) = syn::parse::<LitBool>(attr.clone()) {
        Mode::Dynamic(b.value)
    } else {
        let ident = parse_macro_input!(attr as Ident);
        if ident == "io" {
            Mode::Io
        } else {
            return Error::new_spanned(ident, "expected `true`, `false` or `io`")
                .to_compile_error()
                .into();
        }
    };
    let mut f = parse_macro_input!(item as ItemFn);
    let block = &f.block;
    *f.block = match mode {
        Mode::Dynamic(on) if f.sig.asyncness.is_some() => parse_quote!({
            #flash_path::dynamic(#on, async move #block).await
        }),
        Mode::Dynamic(on) => parse_quote!({
            let __flash_guard = #flash_path::enter_dynamic(#on);
            #block
        }),
        Mode::Io => parse_quote!({
            let __real_io_guard = #flash_path::real_io();
            #block
        }),
    };
    quote!(#f).into()
}
