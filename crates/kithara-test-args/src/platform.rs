use std::{fmt, str::FromStr};

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::{
    Error, Ident, LitStr, Meta, Token,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    token::{Bracket, Paren},
};

use self::TestPlatform::{Apple, Ios};

/// A platform selector and its optional feature availability requirement.
#[derive(Clone)]
pub struct PlatformEntry {
    /// Target selector and runner namespace.
    pub selector: PlatformSelector,
    /// Cargo feature required only for this entry to match.
    pub feature: Option<LitStr>,
}

impl Parse for PlatformEntry {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let selector = input.parse()?;
        let feature = if input.peek(Paren) {
            if !matches!(selector, PlatformSelector::Only(_)) {
                return Err(input.error("only a concrete platform can have a feature qualifier"));
            }
            let content;
            syn::parenthesized!(content in input);
            let key: Ident = content.parse()?;
            if key != "feature" {
                return Err(Error::new(key.span(), "expected feature"));
            }
            let name = parse_feature(&content)?;
            content.parse::<Option<Token![,]>>()?;
            if !content.is_empty() {
                return Err(content.error("unexpected platform qualifier"));
            }
            Some(name)
        } else {
            None
        };
        Ok(Self { selector, feature })
    }
}

pub(crate) fn parse_feature(input: ParseStream<'_>) -> syn::Result<LitStr> {
    input.parse::<Token![=]>()?;
    let name: LitStr = input.parse()?;
    if name.value().is_empty() {
        return Err(Error::new(name.span(), "feature name cannot be empty"));
    }
    Ok(name)
}

/// A platform included in, or excluded from, a test's execution targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformSelector {
    /// Use the shared default selection.
    Default,
    /// Execute once on every target and join every platform's test selection.
    All,
    /// Execute on this platform and expose its runner prefix.
    Only(TestPlatform),
    /// Execute outside this platform.
    Not(TestPlatform),
}

impl PlatformSelector {
    /// Keyword for every platform's shared contracts.
    pub const ALL_NAME: &str = "all";
    /// Test-name prefix for every platform's shared contracts.
    pub const ALL_PREFIX: &str = "platform_all_";
    /// Keyword for the shared default selection.
    pub const DEFAULT_NAME: &str = "default";
    /// Keyword for an excluded platform.
    pub const NOT_NAME: &str = "not";

    fn overlaps(self, other: Self) -> bool {
        match (self, other) {
            (Self::All, _) | (_, Self::All) | (Self::Not(_), Self::Not(_)) => true,
            (Self::Default, _) | (_, Self::Default) => false,
            (Self::Only(left), Self::Only(right)) => {
                left == right || matches!((left, right), (Apple, Ios) | (Ios, Apple))
            }
            (Self::Only(included), Self::Not(excluded))
            | (Self::Not(excluded), Self::Only(included)) => {
                included != excluded && !matches!((included, excluded), (Ios, Apple))
            }
        }
    }
}

impl fmt::Display for PlatformSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str(Self::DEFAULT_NAME),
            Self::All => f.write_str(Self::ALL_NAME),
            Self::Only(platform) => platform.fmt(f),
            Self::Not(platform) => write!(f, "{}({platform})", Self::NOT_NAME),
        }
    }
}

impl Parse for PlatformSelector {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        if name == Self::DEFAULT_NAME {
            return Ok(Self::Default);
        }
        if name == Self::ALL_NAME {
            return Ok(Self::All);
        }
        if name != Self::NOT_NAME {
            return parse_name(&name).map(Self::Only);
        }
        let content;
        syn::parenthesized!(content in input);
        let name: Ident = content.parse()?;
        let platform = parse_name(&name)?;
        if !content.is_empty() {
            return Err(content.error("`not(...)` takes exactly one platform"));
        }
        Ok(Self::Not(platform))
    }
}

fn parse_name(name: &Ident) -> syn::Result<TestPlatform> {
    name.to_string()
        .parse()
        .map_err(|message: String| Error::new(name.span(), message))
}

/// Platform requirements used by omitted and explicit `platform = default`.
/// An empty selection preserves ordinary portable tests without an OS requirement.
pub const DEFAULT_TEST_PLATFORMS: &[PlatformSelector] = &[];

/// The validated shared default selection.
///
/// # Errors
/// Rejects recursive, repeated or overlapping default selectors.
pub fn default_platforms() -> syn::Result<&'static [PlatformSelector]> {
    if DEFAULT_TEST_PLATFORMS.contains(&PlatformSelector::Default) {
        return Err(Error::new(
            Span::call_site(),
            "default cannot refer to itself",
        ));
    }
    validate_selectors(DEFAULT_TEST_PLATFORMS, Span::call_site())?;
    Ok(DEFAULT_TEST_PLATFORMS)
}

/// Reads one selector or a non-empty list after `platform`.
pub(crate) fn parse_platform(input: ParseStream<'_>) -> syn::Result<Vec<PlatformEntry>> {
    input.parse::<Token![=]>()?;
    if !input.peek(Bracket) {
        return Ok(vec![input.parse()?]);
    }
    let content;
    syn::bracketed!(content in input);
    let entries: Vec<PlatformEntry> = content
        .parse_terminated(PlatformEntry::parse, Token![,])?
        .into_iter()
        .collect();
    if entries.is_empty() {
        return Err(content.error("platform list cannot be empty"));
    }
    let selectors: Vec<PlatformSelector> = entries.iter().map(|entry| entry.selector).collect();
    validate_selectors(&selectors, content.span())?;
    Ok(entries)
}

fn validate_selectors(selectors: &[PlatformSelector], span: Span) -> syn::Result<()> {
    for (index, selector) in selectors.iter().enumerate() {
        let previous = &selectors[..index];
        if previous.contains(selector) {
            return Err(Error::new(
                span,
                format!("platform selector `{selector}` is repeated"),
            ));
        }
        if previous.iter().any(|previous| previous.overlaps(*selector)) {
            return Err(Error::new(
                span,
                "platform selectors overlap; each target must run a case once",
            ));
        }
    }
    Ok(())
}

/// A target platform a test, or one of its cases, requires.
///
/// The test attribute compiles a declared test only for its platform and
/// prefixes its name, so a runner can select exactly the tests that need it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TestPlatform {
    /// macOS and iOS: Apple frameworks, decoders and system services.
    Apple,
    /// iOS.
    Ios,
    /// Android.
    Android,
    /// Linux.
    Linux,
    /// Windows.
    Windows,
}

impl TestPlatform {
    /// Every platform a test can declare.
    pub const ALL: [Self; 5] = [
        Self::Apple,
        Self::Ios,
        Self::Android,
        Self::Linux,
        Self::Windows,
    ];

    /// The name a test attribute and a runner use for this platform.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Ios => "ios",
            Self::Android => "android",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }
}

impl fmt::Display for TestPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A `cfg` predicate, with `apple`, `android`, `wasm`, and `flash` naming
/// the platform targets and the crate's `flash` feature.
pub(crate) fn cfg_predicate(meta: &Meta) -> syn::Result<TokenStream> {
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
                .map(cfg_predicate)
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

impl FromStr for TestPlatform {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|platform| platform.name() == value)
            .ok_or_else(|| {
                let known: Vec<_> = Self::ALL.iter().map(|platform| platform.name()).collect();
                format!(
                    "unknown platform `{value}`; known platforms: {}",
                    known.join(", ")
                )
            })
    }
}
