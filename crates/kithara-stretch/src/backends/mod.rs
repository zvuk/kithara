#[cfg(feature = "stretch-identity")]
mod identity;
#[cfg(feature = "stretch-identity")]
pub(crate) use identity::IdentityElastic;

#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
mod varispeed;
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
pub(crate) use varispeed::VarispeedElastic;
