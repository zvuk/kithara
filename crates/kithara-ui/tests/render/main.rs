#![cfg(feature = "render")]

//! What a compiled document draws with (addresses, fonts, pictures, skins) and
//! the surface it mounts into, driven through the public API.

mod address;
mod artwork;
#[cfg(feature = "iced")]
mod fonts;
mod picture_library;
mod picture_sprite;
#[cfg(feature = "iced")]
mod placement;
mod scope;
mod skin_custom;
mod skin_override;
