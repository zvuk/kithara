/// One frame of a named artwork, played by whatever answers its endpoint.
///
/// The endpoint hands over seconds, so a document that binds it to the host's
/// own clock gets an animation without the application owning a timer; one that
/// binds it to something else scrubs the artwork by hand from the same field.
/// This is the sheet contract with a drawing in place of a picture.
#[derive(kithara_derive::Control)]
#[control(size = skin.vis.size)]
pub(crate) struct Lottie;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use kithara_platform::sync::Arc;

    use crate::ids::InternId;

    #[derive(Builder)]
    pub(crate) struct Lottie<'a> {
        pub(crate) artwork: InternId,
        /// The flag that says which of the two artworks stands. It is an endpoint
        /// of its own rather than the control's value, which carries seconds.
        pub(crate) active: Option<&'a Binding>,
        /// The artwork shown while `active` reads true.
        pub(crate) active_artwork: Option<InternId>,
        /// How long one pass through the whole artwork takes.
        pub(crate) seconds: f32,
    }

    use crate::{
        atoms::picture::lottie::{Lottie as Face, Standing},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        lottie::Artwork,
        mount::panel::motion::seconds,
        render::{Ctx, ReadValue, Skin},
    };

    impl Draws for Lottie<'_> {
        type Painter = Face;

        fn data(&self, read: Reading<'_>) -> Option<Standing> {
            let name = self
                .active_artwork
                .filter(|_| active(self.active, read.ctx))
                .unwrap_or(self.artwork);

            Some(standing(
                read.skin.artwork(read.ctx.ui.resolve(name)).cloned(),
                self.seconds,
                seconds(read.value),
            ))
        }

        fn painter(&self, _skin: &Skin) -> Face {
            Face
        }
    }

    /// Which artwork stands, as the flag's own endpoint says.
    fn active(binding: Option<&Binding>, ctx: Ctx<'_, '_>) -> bool {
        binding.is_some_and(|binding| flagged(ctx.read(binding)))
    }

    pub(crate) fn flagged(value: Option<ReadValue<'_>>) -> bool {
        matches!(value, Some(ReadValue::Bool(true)))
    }

    pub(crate) fn standing(artwork: Option<Arc<Artwork>>, pass: f32, seconds: f32) -> Standing {
        Standing {
            frame: artwork
                .as_ref()
                .map_or(0.0, |artwork| artwork.frame_at(seconds, pass)),
            artwork,
        }
    }

    /// What a reading turns into, measured through the mapping the control
    /// itself uses rather than through the arithmetic under it.
    #[cfg(test)]
    mod tests {
        use kithara_test_utils::kithara;

        use super::standing;

        mod consts {
            /// The pass a document would give the shipped artwork: long enough to
            /// read.
            pub(super) const PASS: f32 = 2.0;
        }

        fn frame(name: &str, pass: f32, seconds: f32) -> f64 {
            standing(crate::lottie::builtin_artwork(name).cloned(), pass, seconds).frame
        }

        #[kithara::test]
        fn a_reading_partway_through_a_pass_stands_at_a_later_frame() {
            assert!(
                frame("pulse", consts::PASS, consts::PASS / 2.0)
                    > frame("pulse", consts::PASS, 0.0)
            );
        }

        /// The whole point of a pass: a clock that keeps running keeps playing,
        /// rather than stopping on the last frame it reached.
        #[kithara::test]
        fn a_reading_a_whole_pass_later_comes_back_to_the_same_frame() {
            assert_eq!(
                frame("pulse", consts::PASS, consts::PASS),
                frame("pulse", consts::PASS, 0.0)
            );
        }

        /// An artwork the toolkit does not ship draws nothing, which is what an
        /// unbound control does everywhere else.
        #[kithara::test]
        fn an_artwork_the_toolkit_does_not_ship_stands_at_no_frame() {
            assert_eq!(frame("nothing-of-the-sort", consts::PASS, 1.0), 0.0);
        }
    }
}
