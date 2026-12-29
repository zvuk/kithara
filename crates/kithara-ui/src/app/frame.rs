use masonry::{accesskit::TreeUpdate, vello::Scene};

use crate::masonry::{
    external::ExternalImageDeclaration, shader::ShaderDeclaration, vis::VisDeclaration,
};

/// One complete retained frame: shader images, device pictures to bind, Vello
/// commands, then native Vis draws.
#[non_exhaustive]
pub struct Frame {
    access: Option<TreeUpdate>,
    scene: Scene,
    external_images: Vec<ExternalImageDeclaration>,
    shaders: Vec<ShaderDeclaration>,
    vis: Vec<VisDeclaration>,
}

impl Frame {
    pub(super) fn new(
        scene: Scene,
        external_images: Vec<ExternalImageDeclaration>,
        shaders: Vec<ShaderDeclaration>,
        vis: Vec<VisDeclaration>,
        access: Option<TreeUpdate>,
    ) -> Self {
        Self {
            access,
            scene,
            external_images,
            shaders,
            vis,
        }
    }

    /// Device pictures custom widgets drew into the Vello scene, each once.
    /// The host binds every one before it rasterises the scene, to its
    /// producer's texture or a placeholder; see [`ExternalImageDeclaration`].
    #[must_use]
    pub fn external_images(&self) -> &[ExternalImageDeclaration] {
        &self.external_images
    }

    /// The Vello scene drawn before native effects.
    #[must_use]
    pub const fn scene(&self) -> &Scene {
        &self.scene
    }

    /// Document shader images referenced by the Vello scene.
    #[must_use]
    pub fn shaders(&self) -> &[ShaderDeclaration] {
        &self.shaders
    }

    /// Returns the scene and its `AccessKit` update when the host enabled the tree.
    #[must_use]
    pub fn split(self) -> (Scene, Option<TreeUpdate>) {
        (self.scene, self.access)
    }

    /// Native visualiser draws for the same frame, in logical window coordinates.
    #[must_use]
    pub fn vis(&self) -> &[VisDeclaration] {
        &self.vis
    }
}

impl From<Frame> for Scene {
    fn from(frame: Frame) -> Self {
        frame.split().0
    }
}
