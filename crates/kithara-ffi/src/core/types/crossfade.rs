/// The outgoing and incoming amplitudes at one point of the owner's gain law.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
pub struct FfiCrossfadeGains {
    pub outgoing: f32,
    pub incoming: f32,
}
