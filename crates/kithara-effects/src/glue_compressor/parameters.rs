use kithara_derive::Ranged;

/// Strength of the linked bus compression, from exact bypass to full compression.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 1.0, default = 0.3333333333333333)]
pub struct Amount(f64);

/// Native parameter indices of a glue compressor. Tempo is processing context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[repr(usize)]
pub enum GlueCompressorParam {
    Amount,
}

impl TryFrom<usize> for GlueCompressorParam {
    type Error = usize;

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        if index == Self::Amount as usize {
            Ok(Self::Amount)
        } else {
            Err(index)
        }
    }
}
