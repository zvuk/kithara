use crate::size::SizeSpec;

/// Content the application registered under a kind, standing in the box the
/// document declares for it.
///
/// The toolkit knows only the name. The box defaults to `Fill`. A
/// widget that wants its intrinsic size declares `Shrink` on that axis.
#[derive(kithara_derive::Control)]
#[control(size = SizeSpec::FILL)]
pub(crate) struct Custom;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;

    use crate::ids::InternId;

    #[derive(Builder)]
    pub(crate) struct Custom {
        pub(crate) kind: InternId,
    }

    impl Custom {
        pub(crate) const fn new(kind: InternId) -> Self {
            Self { kind }
        }
    }
}
