use kithara_platform::{sync::Arc, time::Duration};
use thiserror::Error;

use crate::{
    error::UiDocError,
    layout::GeometryError,
    masonry::retained::MasonryRootError,
    registry::EndpointRegistry,
    render::{
        Reads, Skin, UiEvent,
        custom::CustomKinds,
        presentation::{Rejected, Transition},
    },
    source::{SourceResolver, UiConfig},
    text::TextDoc,
    view::ViewState,
};

/// What a host needs from an application to show it and keep it fed.
///
/// Nothing here names a toolkit. Which host picks this up is decided by the
/// feature the crate was built with, not by the application.
pub trait App {
    /// The menu a context request asks for, or nothing.
    fn context_menu(
        &self,
        _request: &crate::render::ContextRequest,
    ) -> Option<kithara_ui_menu::Menu> {
        None
    }

    /// The layout entry to compile for the state the application is in now.
    fn document(&self) -> &str;

    /// Absolute deadline on the UI clock. Zero requests the next frame.
    fn next_wake(&self) -> Option<Duration> {
        None
    }

    /// Hands the host the values the document binds to, for as long as the
    /// call lasts.
    ///
    /// Scoped rather than returned. An application that answers its endpoints
    /// by walking its own state builds that walk on the stack. The walk borrows
    /// the application, so the application has no inner reference to hand back.
    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R;

    /// The viewport changed, in logical points. Applications can derive menu facts
    /// from this size without keeping a second layout state.
    fn resized(&mut self, width: f32, height: f32) {
        let _ = (width, height);
    }

    /// Registers a cross-thread wake callback that requests an immediate redraw.
    fn set_waker(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        let _ = wake;
    }

    /// The skin to paint the state the application is in now.
    ///
    /// A skin is the application's, not the host's. Which skin it wears is part
    /// of what it is showing. It can turn to another skin whenever it likes.
    /// The host follows that the same way it follows a change of document.
    fn skin(&self) -> &Skin;

    /// Advances anything that moves on its own. Called once per frame.
    fn tick(&mut self) {}

    /// Request for the current document revision.
    fn transition(&self) -> Option<&Transition> {
        None
    }

    /// Told what the document turned for itself, after every turn.
    ///
    /// The host owns the screen's own state. An application that feeds the page
    /// on screen has no other way to learn which page that is. Reading it is
    /// all this is for: writing it back is the host's business.
    fn turned(&mut self, view: &ViewState) {
        let _ = view;
    }

    /// Applies one event the document published.
    fn update(&mut self, event: UiEvent);
}

/// Everything a host needs besides the application itself.
#[derive(bon::Builder, Clone, Copy)]
#[non_exhaustive]
pub struct Config<'a> {
    /// The caption catalog every `@key` in the document resolves against.
    pub text: &'a TextDoc,
    /// Which endpoints the document can bind to.
    pub endpoints: &'a dyn EndpointRegistry,
    /// Where document sources are read from.
    pub resolver: &'a dyn SourceResolver,
    /// Window title. Ignored by a host that does not own a window.
    #[builder(default = "")]
    pub title: &'a str,
    /// The extensions this application registers, which is what a `Custom`
    /// control resolves its kind against. The same set is what the document is
    /// compiled against, so a kind nothing registered is refused there rather
    /// than mounted as a blank box.
    pub kinds: Option<&'a CustomKinds>,
    /// Smallest window the document is laid out for, in logical points.
    /// Ignored by a host that does not own a window.
    pub min_size: Option<(u32, u32)>,
    /// The configuration this host compiles its document against. Absent
    /// defaults to [`UiConfig::default`]. The host ignores `custom_kinds` on
    /// the value here either way. [`Ui::new`](super::Ui::new) always overwrites
    /// it from [`Self::kinds`]. Registering an extension kind is code's
    /// business, not a passed configuration's.
    pub settings: Option<&'a UiConfig>,
    /// Whether the system draws the window frame. A document that carries its
    /// own title bar, drag region, and window buttons wants this off. Otherwise
    /// the two frames are drawn one inside the other.
    ///
    /// Ignored by a host that does not own a window.
    #[builder(default = true)]
    pub decorations: bool,
}

/// Why a UI could not be brought up or kept running.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RunError {
    #[error(transparent)]
    Transition(#[from] Box<Rejected>),
    #[error(transparent)]
    Geometry(#[from] GeometryError),
    /// The document did not compile.
    #[error(transparent)]
    Document(#[from] UiDocError),
    /// The host could not mount the document, or could not keep running.
    #[error("{0}")]
    Host(String),
}

impl From<MasonryRootError> for RunError {
    fn from(error: MasonryRootError) -> Self {
        match error {
            MasonryRootError::Geometry(source) => Self::Geometry(source),
            other => Self::Host(other.to_string()),
        }
    }
}
