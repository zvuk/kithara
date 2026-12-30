pub(crate) const SIMILARITY_CONFIG_REL: &str = ".config/similarity.toml";
pub(crate) const SIMILARITY_SCHEMA_VERSION: u32 = 3;
pub(crate) const CONFIG_INSTALL_HINT: &str = "cargo install similarity-rs";

#[cfg(test)]
pub(crate) const NEWTYPE: &str = r#"
        struct Count(u64);
        impl Count { fn next(&self) -> u64 { self.0 + 1 } }
    "#;
