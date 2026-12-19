use std::{
    ffi::c_void,
    num::NonZeroUsize,
    ptr::{self, NonNull},
};

use super::ffi::{vDSP_DFT_DestroySetup, vDSP_DFT_Execute, vDSP_DFT_zrop_CreateSetup};

mod consts {
    /// `vDSP_DFT_FORWARD`.
    pub(super) const FORWARD: i32 = 1;
    /// `vDSP_DFT_INVERSE`.
    pub(super) const INVERSE: i32 = -1;
}

/// Why a real DFT could not be built or run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DftError {
    #[error("vDSP has no real DFT of this length")]
    Setup,
    #[error("buffer shape does not match the DFT")]
    Shape,
}

/// `vDSP_DFT_zrop`: forward and inverse real DFT of `len` samples, where
/// `len = f*2^n` with `f` in 1, 3, 5, 15 and `n >= 4`.
///
/// Forward takes even and odd samples, `len / 2` each. It writes doubled
/// bins `0..len / 2`, with real Nyquist in `im[0]` and real DC in `re[0]`.
/// Inverse takes that packing and writes even and odd samples. vDSP scales
/// the inverse by `len` against the mathematical inverse of the packed bins.
///
/// vDSP picks its algorithm by where the planes sit, and two algorithms
/// round the same input differently. Every plane starts on [`Self::ALIGN`],
/// where the placement no longer changes the pick, so the output is a
/// function of the input alone.
pub struct RealDft {
    setup: NonNull<c_void>,
    inverse: NonNull<c_void>,
    half: NonZeroUsize,
}

// SAFETY: RealDft owns its setups and destroys each once, on drop.
unsafe impl Send for RealDft {}

// SAFETY: vDSP_DFT_Execute only reads the setup, and vDSP allows concurrent calls on one setup.
unsafe impl Sync for RealDft {}

impl RealDft {
    /// The byte boundary every plane starts on.
    pub const ALIGN: usize = 64;

    /// # Errors
    /// [`DftError::Setup`] when vDSP has no real DFT of `len` samples.
    pub fn new(len: usize) -> Result<Self, DftError> {
        let half = NonZeroUsize::new(len / 2).ok_or(DftError::Setup)?;
        // SAFETY: a null previous setup asks vDSP for a fresh one; vDSP returns null for an unsupported length.
        let setup = unsafe { vDSP_DFT_zrop_CreateSetup(ptr::null_mut(), len, consts::FORWARD) };
        let setup = NonNull::new(setup).ok_or(DftError::Setup)?;
        // SAFETY: setup is live; vDSP shares its tables with the inverse of this length.
        let inverse = unsafe { vDSP_DFT_zrop_CreateSetup(setup.as_ptr(), len, consts::INVERSE) };
        if let Some(inverse) = NonNull::new(inverse) {
            Ok(Self {
                setup,
                inverse,
                half,
            })
        } else {
            // SAFETY: setup came from CreateSetup and is destroyed once on this path.
            unsafe { vDSP_DFT_DestroySetup(setup.as_ptr()) };
            Err(DftError::Setup)
        }
    }

    /// # Errors
    /// [`DftError::Shape`] when a plane is not `len / 2` long or does not
    /// start on [`Self::ALIGN`].
    pub fn execute(
        &self,
        [even, odd]: [&[f32]; 2],
        [re, im]: [&mut [f32]; 2],
    ) -> Result<(), DftError> {
        self.check([even, odd, &*re, &*im])?;
        // SAFETY: setup is live and was created for 2 * half real samples.
        // SAFETY: even and odd hold half readable floats; re and im hold half writable floats.
        // SAFETY: the output planes are exclusive borrows, so they overlap neither input.
        unsafe {
            vDSP_DFT_Execute(
                self.setup.as_ptr(),
                even.as_ptr(),
                odd.as_ptr(),
                re.as_mut_ptr(),
                im.as_mut_ptr(),
            );
        }
        Ok(())
    }

    /// Packed bins to even and odd samples.
    ///
    /// # Errors
    /// [`DftError::Shape`] when a plane is not `len / 2` long or does not
    /// start on [`Self::ALIGN`].
    pub fn inverse(
        &self,
        [re, im]: [&[f32]; 2],
        [even, odd]: [&mut [f32]; 2],
    ) -> Result<(), DftError> {
        self.check([re, im, &*even, &*odd])?;
        // SAFETY: inverse is live and was created for 2 * half real samples.
        // SAFETY: re and im hold half readable floats; even and odd hold half writable floats.
        // SAFETY: the output planes are exclusive borrows, so they overlap neither input.
        unsafe {
            vDSP_DFT_Execute(
                self.inverse.as_ptr(),
                re.as_ptr(),
                im.as_ptr(),
                even.as_mut_ptr(),
                odd.as_mut_ptr(),
            );
        }
        Ok(())
    }

    fn check(&self, planes: [&[f32]; 4]) -> Result<(), DftError> {
        let half = self.half.get();
        if planes
            .iter()
            .any(|plane| plane.len() != half || !plane.as_ptr().addr().is_multiple_of(Self::ALIGN))
        {
            Err(DftError::Shape)
        } else {
            Ok(())
        }
    }
}

impl Drop for RealDft {
    fn drop(&mut self) {
        // SAFETY: inverse came from vDSP_DFT_zrop_CreateSetup and is destroyed exactly once.
        unsafe { vDSP_DFT_DestroySetup(self.inverse.as_ptr()) };
        // SAFETY: setup came from vDSP_DFT_zrop_CreateSetup and is destroyed exactly once.
        unsafe { vDSP_DFT_DestroySetup(self.setup.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{DftError, RealDft};

    const UNWRITTEN: f32 = -1.0;

    /// `N` samples on the boundary `RealDft` takes its planes on.
    #[repr(C, align(64))]
    struct Plane<const N: usize>([f32; N]);

    #[kithara::test(platform = apple, native)]
    fn inverse_of_the_forward_impulse_is_the_impulse_times_twice_the_length() {
        let dft = RealDft::new(16).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
        let even = Plane([1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let odd = Plane([0.0_f32; 8]);
        let (mut re, mut im) = (Plane([UNWRITTEN; 8]), Plane([UNWRITTEN; 8]));
        dft.execute([&even.0, &odd.0], [&mut re.0, &mut im.0])
            .expect("aligned forward planes");
        let (mut even_out, mut odd_out) = (Plane([UNWRITTEN; 8]), Plane([UNWRITTEN; 8]));
        dft.inverse([&re.0, &im.0], [&mut even_out.0, &mut odd_out.0])
            .expect("aligned inverse planes");
        let peak = 32.0 * 16.0 * f32::EPSILON;
        assert!(
            (even_out.0[0] - 32.0).abs() <= peak,
            "vDSP scales the inverse by 16 and the forward by 2"
        );
        assert!(
            even_out.0[1..]
                .iter()
                .chain(odd_out.0.iter())
                .all(|sample| sample.abs() <= peak),
            "every other sample of the impulse stays zero"
        );
    }

    #[kithara::test(platform = apple, native)]
    fn inverse_refuses_planes_of_another_length() {
        let dft = RealDft::new(32).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
        let (re, im, short) = (
            Plane([0.0_f32; 16]),
            Plane([0.0_f32; 16]),
            Plane([0.0_f32; 8]),
        );
        let (mut even, mut odd) = (Plane([0.0_f32; 16]), Plane([0.0_f32; 16]));
        let mut short_odd = Plane([0.0_f32; 15]);
        assert_eq!(
            dft.inverse([&re.0, &short.0], [&mut even.0, &mut odd.0]),
            Err(DftError::Shape)
        );
        assert_eq!(
            dft.inverse([&re.0, &im.0], [&mut even.0, &mut short_odd.0]),
            Err(DftError::Shape)
        );
        assert_eq!(
            dft.inverse([&re.0, &im.0], [&mut even.0, &mut odd.0]),
            Ok(())
        );
    }

    /// vDSP picks its algorithm by where the planes sit, so one off the boundary
    /// could round the same frame differently.
    #[kithara::test(platform = apple, native)]
    #[case::re([1, 0, 0, 0])]
    #[case::im([0, 1, 0, 0])]
    #[case::even([0, 0, 1, 0])]
    #[case::odd([0, 0, 0, 1])]
    fn inverse_refuses_a_plane_off_the_boundary(#[case] shift: [usize; 4]) {
        let dft = RealDft::new(32).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
        let (re, im) = (Plane([0.0_f32; 17]), Plane([0.0_f32; 17]));
        let (mut even, mut odd) = (Plane([0.0_f32; 17]), Plane([0.0_f32; 17]));
        let [r, i, e, o] = shift;
        assert_eq!(
            dft.inverse(
                [&re.0[r..r + 16], &im.0[i..i + 16]],
                [&mut even.0[e..e + 16], &mut odd.0[o..o + 16]],
            ),
            Err(DftError::Shape)
        );
        assert_eq!(
            dft.inverse(
                [&re.0[..16], &im.0[..16]],
                [&mut even.0[..16], &mut odd.0[..16]]
            ),
            Ok(())
        );
    }
}
