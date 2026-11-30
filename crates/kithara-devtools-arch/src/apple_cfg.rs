use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{Expr, Lit, Meta, Token, punctuated::Punctuated};

pub(super) fn in_meta(meta: &Meta) -> bool {
    match meta {
        Meta::NameValue(value) => {
            let Expr::Lit(expr) = &value.value else {
                return false;
            };
            let Lit::Str(literal) = &expr.lit else {
                return false;
            };
            match literal.value().as_str() {
                "macos" | "ios" => value.path.is_ident("target_os"),
                "apple" => value.path.is_ident("target_vendor"),
                _ => false,
            }
        }
        Meta::List(list) => {
            ["cfg", "cfg_attr", "all", "any", "not"]
                .iter()
                .any(|name| list.path.is_ident(*name))
                && list
                    .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                    .is_ok_and(|nested| nested.iter().any(in_meta))
        }
        Meta::Path(_) => false,
    }
}

fn in_condition(tokens: TokenStream) -> bool {
    syn::parse2::<Meta>(tokens).is_ok_and(|meta| in_meta(&meta))
}

pub(super) fn in_tokens(tokens: TokenStream) -> bool {
    let tokens: Vec<_> = tokens.into_iter().collect();
    tokens.windows(2).any(|window| {
        matches!(window,
            [TokenTree::Punct(hash), TokenTree::Group(group)]
                if hash.as_char() == '#' && group.delimiter() == Delimiter::Bracket
                    && in_condition(group.stream()))
    }) || tokens
        .iter()
        .any(|token| matches!(token, TokenTree::Group(group) if in_tokens(group.stream())))
}
