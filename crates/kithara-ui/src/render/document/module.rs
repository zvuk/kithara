use crate::{
    ids::InternId,
    layout::{FrameCorners, FrameSides},
    module::ChromeStyle,
};

/// Resolved toolkit-neutral description of one compiled module shell.
#[derive(Debug)]
#[non_exhaustive]
pub struct Module<'a> {
    pub(super) assign: &'a [InternId],
    pub(super) chrome: ChromeStyle,
    pub(super) round: FrameCorners,
    pub(super) frame: FrameSides,
    pub(super) instance: InternId,
    pub(super) module: InternId,
    pub(super) chip: Option<InternId>,
    pub(super) footer: Option<String>,
    pub(super) title: Option<InternId>,
    pub(super) chrome_hosted: bool,
    pub(super) drop: bool,
    pub(super) collapsed: bool,
    pub(super) corners: bool,
}

impl Module<'_> {
    /// Assignment label identifiers.
    #[must_use]
    pub const fn assign(&self) -> &[InternId] {
        self.assign
    }

    /// Optional chip identifier.
    #[must_use]
    pub const fn chip(&self) -> Option<InternId> {
        self.chip
    }

    /// Module chrome style.
    #[must_use]
    pub const fn chrome(&self) -> ChromeStyle {
        self.chrome
    }

    /// Whether chrome interaction is owned by a retained host.
    #[must_use]
    pub const fn chrome_hosted(&self) -> bool {
        self.chrome_hosted
    }

    /// Whether the module body is collapsed.
    #[must_use]
    pub const fn collapsed(&self) -> bool {
        self.collapsed
    }

    /// Whether decorative frame corners are drawn.
    #[must_use]
    pub const fn corners(&self) -> bool {
        self.corners
    }

    /// Module frame sides.
    #[must_use]
    pub const fn frame(&self) -> FrameSides {
        self.frame
    }

    /// Compiled instance identifier.
    #[must_use]
    pub const fn instance(&self) -> InternId {
        self.instance
    }

    /// Compiled module identifier.
    #[must_use]
    pub const fn module(&self) -> InternId {
        self.module
    }

    /// The window corners this module stands at, which are the ones its frame
    /// radius rounds.
    #[must_use]
    pub const fn round(&self) -> FrameCorners {
        self.round
    }

    /// Takes the resolved footer text.
    #[must_use]
    pub fn take_footer(&mut self) -> Option<String> {
        self.footer.take()
    }

    /// Whether the module takes dropped rows.
    #[must_use]
    pub const fn takes_drops(&self) -> bool {
        self.drop
    }

    /// Optional title identifier.
    #[must_use]
    pub const fn title(&self) -> Option<InternId> {
        self.title
    }
}
