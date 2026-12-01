use std::{fmt, str::FromStr};

use syn::{
    Error, Ident, Token,
    parse::{Parse, ParseStream},
};

/// A platform included in, or excluded from, a test's execution targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformSelector {
    /// Execute once on every target and join every platform's test selection.
    All,
    /// Execute on this platform and expose its runner prefix.
    Only(TestPlatform),
    /// Execute outside this platform.
    Not(TestPlatform),
}

impl PlatformSelector {
    fn overlaps(self, other: Self) -> bool {
        use TestPlatform::{Apple, Ios};

        match (self, other) {
            (Self::All, _) | (_, Self::All) | (Self::Not(_), Self::Not(_)) => true,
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
            Self::All => f.write_str("all"),
            Self::Only(platform) => platform.fmt(f),
            Self::Not(platform) => write!(f, "not({platform})"),
        }
    }
}

impl Parse for PlatformSelector {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        if name == "all" {
            return Ok(Self::All);
        }
        if name != "not" {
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

/// Reads one selector or a non-empty list after `platform`.
pub(crate) fn parse_platform(input: ParseStream<'_>) -> syn::Result<Vec<PlatformSelector>> {
    input.parse::<Token![=]>()?;
    if !input.peek(syn::token::Bracket) {
        return Ok(vec![input.parse()?]);
    }
    let content;
    syn::bracketed!(content in input);
    let mut selectors = Vec::new();
    for selector in content.parse_terminated(PlatformSelector::parse, Token![,])? {
        if selectors.contains(&selector) {
            return Err(content.error(format!("platform selector `{selector}` is repeated")));
        }
        if selectors
            .iter()
            .any(|previous: &PlatformSelector| previous.overlaps(selector))
        {
            return Err(
                content.error("platform selectors overlap; each target must run a case once")
            );
        }
        selectors.push(selector);
    }
    if selectors.is_empty() {
        return Err(content.error("platform list cannot be empty"));
    }
    Ok(selectors)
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
