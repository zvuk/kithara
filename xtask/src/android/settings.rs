use std::{fs, path::Path};

use anyhow::{Context, Result, bail};
use regex::Regex;

pub(super) fn check(root: &Path) -> Result<()> {
    let path = root.join("android/settings.gradle.kts");
    let settings = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    check_resolvers(&settings).with_context(|| format!("check {}", path.display()))
}

/// Check quoted plugin IDs and skip comments.
fn check_resolvers(settings: &str) -> Result<()> {
    let tokens = Regex::new(r#"//[^\n]*|(?s:/\*.*?\*/)|"([^"\n]*)""#)?;
    for token in tokens.captures_iter(settings) {
        if let Some(id) = token.get(1).map(|value| value.as_str())
            && !id.contains(char::is_whitespace)
            && id.contains("resolver")
            && (id.contains("toolchain") || id.contains("foojay"))
        {
            bail!("Remove external toolchain resolver {id}. Use the installed JDK.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradle_settings_use_the_installed_jdk() {
        check(&crate::testing::workspace::root()).unwrap();
        check_resolvers(
            r#"// id("org.gradle.toolchains.foojay-resolver")
            plugins { id("org.jetbrains.kotlin.android") }"#,
        )
        .unwrap();
        for id in [
            "org.gradle.toolchains.foojay-resolver-convention",
            "org.gradle.toolchains.foojay-resolver",
            "example.toolchain-resolver",
        ] {
            let settings = format!("plugins {{ id(\n  \"{id}\"\n) version \"1.0.0\" }}");
            let error = check_resolvers(&settings).unwrap_err();
            assert!(error.to_string().contains(id));
        }
    }
}
