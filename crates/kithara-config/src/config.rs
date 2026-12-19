/// Retained configuration that exposes an owned control-thread snapshot.
///
/// Snapshotting can clone or allocate and does not imply realtime safety.
/// Validation, preparation and application stay with the domain owner.
/// ```compile_fail
/// #[derive(kithara_config::Config)]
/// struct Resource<T> { #[config(value)] resource: T }
/// ```
pub trait Config {
    /// Readable values; construction-only resources and secrets are excluded.
    type Values;

    /// Reads values without exposing excluded construction inputs.
    /// ```compile_fail
    /// #[derive(kithara_config::Config)]
    /// struct Secret { #[config(skip = "credential")] token: String }
    /// let config = Secret::builder().token(String::from("private")).build();
    /// let _ = kithara_config::Config::values(&config).token;
    /// ```
    fn values(&self) -> Self::Values;
}

/// An owner that retains the configuration governing its behavior.
///
/// Consumers must read settings through this reference. A snapshot from
/// [`Config::values`] is for observation, not a second mutable source.
/// The derive accepts exactly one configuration binding.
///
/// ```compile_fail
/// #[derive(kithara_config::Config)]
/// #[config(builder(none), fields(value))]
/// struct Settings { level: u8 }
/// #[derive(kithara_config::ConfigOwner)]
/// #[config_owner(inner)]
/// #[config_owner(delegate(inner))]
/// struct Owner { inner: Settings }
/// ```
pub trait ConfigOwner {
    /// The retained configuration type.
    type Config: Config;

    /// The configuration used by this owner.
    fn config(&self) -> &Self::Config;
}
