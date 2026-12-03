use proc_macro2::TokenStream;
use quote::{ToTokens, quote};
use syn::{
    Error, Expr, Ident, LitStr, Meta, Token,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
};

use crate::{
    PlatformEntry,
    args::TestArgs,
    platform::{parse_feature, parse_platform},
};

/// Values and options of one `#[case(values; options)]` row.
///
/// An optional leading `platform = <selector>` or `platform = [<selectors>]`
/// selects target variants for this case. A selector is a platform name or
/// `not(<name>)`. Options after `;`: `cfg(<predicate>)` compiles the case only
/// where the predicate holds, `ignore(<predicate>, "<reason>")` ignores it
/// there, `timeout(<budget>)` replaces the test budget, and `miri` selects
/// the case for Miri. Predicates are `cfg` predicates where `apple`,
/// `android`, `wasm` and `flash` name the platform targets and the crate's
/// `flash` feature.
#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct CaseArgs {
    platform: Vec<PlatformEntry>,
    feature: Option<LitStr>,
    values: Vec<Expr>,
    cfg: Option<TokenStream>,
    ignore: Option<(TokenStream, LitStr)>,
    timeout: Option<Ident>,
    #[field(get(copy))]
    miri: bool,
}

impl Parse for CaseArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        args.parse_prefixes(input)?;
        args.parse_values(input)?;
        if input.parse::<Option<Token![;]>>()?.is_some() {
            args.parse_options(input)?;
        }
        Ok(args)
    }
}

impl CaseArgs {
    /// Read declaration prefixes without interpreting a macro template's input values.
    ///
    /// # Errors
    /// Rejects invalid or repeated platform and feature declarations.
    pub fn parse_declaration(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        args.parse_prefixes(input)?;
        let _ = input.parse::<TokenStream>()?;
        Ok(args)
    }

    fn parse_prefixes(&mut self, input: ParseStream<'_>) -> syn::Result<()> {
        while input
            .fork()
            .parse::<Ident>()
            .is_ok_and(|ident| ident == "platform" || ident == "feature")
            && input.peek2(Token![=])
        {
            let key: Ident = input.parse()?;
            if key == "platform" {
                if !self.platform.is_empty() {
                    return Err(Error::new(key.span(), "platform is repeated"));
                }
                self.platform = parse_platform(input)?;
            } else {
                let name = parse_feature(input)?;
                if self.feature.replace(name).is_some() {
                    return Err(Error::new(key.span(), "feature is repeated"));
                }
            }
            if !input.is_empty() && !input.peek(Token![;]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(())
    }

    fn parse_values(&mut self, input: ParseStream<'_>) -> syn::Result<()> {
        while !input.is_empty() && !input.peek(Token![;]) {
            self.values.push(input.parse()?);
            if input.is_empty() || input.peek(Token![;]) {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(())
    }

    fn parse_options(&mut self, input: ParseStream<'_>) -> syn::Result<()> {
        while !input.is_empty() {
            let option: Ident = input.parse()?;
            if self.parse_option(&option, input)? {
                return Err(Error::new(
                    option.span(),
                    format!("case option `{option}` is repeated"),
                ));
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(())
    }

    fn parse_option(&mut self, option: &Ident, input: ParseStream<'_>) -> syn::Result<bool> {
        match option.to_string().as_str() {
            "cfg" => self.parse_cfg_option(input),
            "ignore" => self.parse_ignore_option(input),
            "timeout" => {
                let content;
                syn::parenthesized!(content in input);
                Ok(self
                    .timeout
                    .replace(TestArgs::parse_budget(&content)?)
                    .is_some())
            }
            "miri" => Ok(std::mem::replace(&mut self.miri, true)),
            other => Err(Error::new(
                option.span(),
                format!("unknown case option: {other}"),
            )),
        }
    }

    fn parse_cfg_option(&mut self, input: ParseStream<'_>) -> syn::Result<bool> {
        let content;
        syn::parenthesized!(content in input);
        let condition = predicate(&content.parse()?)?;
        if !content.is_empty() {
            return Err(content.error("unexpected tokens after `cfg` predicate"));
        }
        Ok(self.cfg.replace(condition).is_some())
    }

    fn parse_ignore_option(&mut self, input: ParseStream<'_>) -> syn::Result<bool> {
        let content;
        syn::parenthesized!(content in input);
        let condition = predicate(&content.parse()?)?;
        content.parse::<Token![,]>()?;
        let reason = content.parse()?;
        if !content.is_empty() {
            return Err(
                content.error("unexpected tokens after `ignore(<predicate>, \"<reason>\")`")
            );
        }
        Ok(self.ignore.replace((condition, reason)).is_some())
    }
}

fn predicate(meta: &Meta) -> syn::Result<TokenStream> {
    match meta {
        Meta::Path(path) => Ok(match path.get_ident().map(Ident::to_string).as_deref() {
            Some("apple") => quote!(any(target_os = "macos", target_os = "ios")),
            Some("android") => quote!(target_os = "android"),
            Some("wasm") => quote!(target_arch = "wasm32"),
            Some("flash") => quote!(feature = "flash"),
            _ => path.to_token_stream(),
        }),
        Meta::NameValue(_) => Ok(meta.to_token_stream()),
        Meta::List(list)
            if ["not", "any", "all"]
                .iter()
                .any(|op| list.path.is_ident(op)) =>
        {
            let operator = &list.path;
            let operands = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?
                .iter()
                .map(predicate)
                .collect::<syn::Result<Vec<_>>>()?;
            if list.path.is_ident("not") && operands.len() != 1 {
                return Err(Error::new_spanned(
                    &list.path,
                    "`not(...)` takes exactly one predicate",
                ));
            }
            Ok(quote!(#operator(#(#operands),*)))
        }
        Meta::List(list) => Err(Error::new_spanned(
            &list.path,
            "expected `not`, `any` or `all`",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::CaseArgs;

    #[test]
    fn case_predicates_accept_cfg_identities_and_require_one_not_operand() -> syn::Result<()> {
        for predicate in ["all()", "any()", "not(all())", "not(any())"] {
            let case = syn::parse_str::<CaseArgs>(&format!(
                "1; cfg({predicate}), ignore({predicate}, \"manual\")"
            ))?;
            assert!(case.cfg().is_some(), "{predicate}");
            assert!(case.ignore().is_some(), "{predicate}");
        }
        for predicate in ["not()", "not(flash, wasm)"] {
            for option in [
                format!("cfg({predicate})"),
                format!("ignore({predicate}, \"manual\")"),
            ] {
                assert!(syn::parse_str::<CaseArgs>(&format!("1; {option}")).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn case_timeout_accepts_tiers_and_rejects_literals_or_duplicates() -> syn::Result<()> {
        let case = syn::parse_str::<CaseArgs>("1; timeout(Long)")?;
        assert_eq!(
            case.timeout().map(ToString::to_string).as_deref(),
            Some("Long")
        );
        for invalid in [
            "1; timeout(Duration::from_secs(5))",
            "1; timeout(Short)",
            "1; timeout(Long), timeout(Heavy)",
        ] {
            assert!(syn::parse_str::<CaseArgs>(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }
}
