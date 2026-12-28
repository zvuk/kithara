#[cfg(feature = "render")]
use super::artwork::ArtLibrary;
use crate::shader::ShaderCache;

#[derive(Default)]
pub(crate) struct Resources {
    #[cfg(feature = "render")]
    pub(crate) art: ArtLibrary,
    pub(crate) shaders: ShaderCache,
}

impl Resources {
    pub(crate) fn finish_art(&mut self) -> bool {
        #[cfg(feature = "render")]
        {
            self.art
                .controls
                .retain(|_, items| items.iter().any(Option::is_some));
            self.art.animates()
        }
        #[cfg(not(feature = "render"))]
        false
    }
}
