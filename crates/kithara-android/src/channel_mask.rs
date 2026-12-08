use crate::AndroidBackendError;

/// Android output channel declaration; index masks establish no speaker roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputChannelMask {
    Absent,
    Positional(u32),
    Index(u32),
}

impl TryFrom<(Option<i32>, u16)> for OutputChannelMask {
    type Error = AndroidBackendError;

    /// Validates the output count against the complete mask, including unsupported positions.
    ///
    /// # Errors
    /// Returns a typed error for reserved representations, empty masks or count disagreement.
    fn try_from((mask, channels): (Option<i32>, u16)) -> Result<Self, Self::Error> {
        if channels == 0 {
            return Err(AndroidBackendError::InvalidChannelCount);
        }
        let Some(mask) = mask else {
            return Ok(Self::Absent);
        };
        let bits = u32::from_ne_bytes(mask.to_ne_bytes());
        if bits == 0 || bits == 1 {
            return Ok(Self::Absent);
        }
        let (representation, positions) = (bits >> 30, bits & 0x3fff_ffff);
        if positions.count_ones() != u32::from(channels)
            || (representation == 0 && positions & 3 != 0)
        {
            return Err(AndroidBackendError::InvalidChannelMask {
                mask: bits,
                channels,
            });
        }
        match representation {
            0 => Ok(Self::Positional(positions)),
            2 => Ok(Self::Index(positions)),
            _ => Err(AndroidBackendError::InvalidChannelMask {
                mask: bits,
                channels,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn channel_layout_validates_output_masks() {
        assert_eq!(
            OutputChannelMask::try_from((None, 6)).unwrap(),
            OutputChannelMask::Absent
        );
        for mask in [0, 1] {
            assert_eq!(
                OutputChannelMask::try_from((Some(mask), 6)).unwrap(),
                OutputChannelMask::Absent
            );
        }
        assert!(matches!(
            OutputChannelMask::try_from((None, 0)),
            Err(AndroidBackendError::InvalidChannelCount)
        ));
        for (mask, channels) in [(0x10, 1), (0xc, 2), (0xfc, 6), (0x18fc, 8)] {
            assert_eq!(
                OutputChannelMask::try_from((Some(mask), channels)).unwrap(),
                OutputChannelMask::Positional(u32::try_from(mask).unwrap())
            );
        }
        let index = i32::from_ne_bytes(0x8000_003fu32.to_ne_bytes());
        assert_eq!(
            OutputChannelMask::try_from((Some(index), 6)).unwrap(),
            OutputChannelMask::Index(0x3f)
        );
        for (mask, count) in [(2, 1), (0xc, 6), (0x18fc, 6), (0x4000_0004, 1)] {
            assert!(matches!(
                OutputChannelMask::try_from((Some(mask), count)),
                Err(AndroidBackendError::InvalidChannelMask { .. })
            ));
        }
    }
}
