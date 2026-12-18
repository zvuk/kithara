mod assets;
pub mod endpoints;

pub use assets::{
    DARK_SKIN_PATH, MAJOR_KEY_COLORS, MICRO_PRESET, MINOR_KEY_COLORS, PLAYER_PRESET, SKIN_PATHS,
    TEXT_EN, resolver, skin_doc, text_doc,
};
#[cfg(feature = "render")]
pub use assets::{skin, skins};
