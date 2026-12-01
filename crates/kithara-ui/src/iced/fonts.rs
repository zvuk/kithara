use iced::Font;

use crate::{
    backends::font,
    shaping::FontId,
    skin::{FontFamily, FontWeight},
};

pub const INTER_REGULAR_BYTES: &[u8] = FontId::InterRegular.bytes();
pub const INTER_SEMIBOLD_BYTES: &[u8] = FontId::InterSemibold.bytes();
pub const JETBRAINS_MONO_REGULAR_BYTES: &[u8] = FontId::JetBrainsMonoRegular.bytes();
pub const JETBRAINS_MONO_MEDIUM_BYTES: &[u8] = FontId::JetBrainsMonoMedium.bytes();
pub const JETBRAINS_MONO_SEMIBOLD_BYTES: &[u8] = FontId::JetBrainsMonoSemibold.bytes();
pub const LUCIDE_BYTES: &[u8] = FontId::Lucide.bytes();
pub const SPACE_GROTESK_REGULAR_BYTES: &[u8] = FontId::SpaceGroteskRegular.bytes();
pub const SPACE_GROTESK_MEDIUM_BYTES: &[u8] = FontId::SpaceGroteskMedium.bytes();
pub const SPACE_GROTESK_SEMIBOLD_BYTES: &[u8] = FontId::SpaceGroteskSemibold.bytes();
pub const SPACE_GROTESK_BOLD_BYTES: &[u8] = FontId::SpaceGroteskBold.bytes();

pub const FONT_BYTES: [&[u8]; 10] = [
    INTER_REGULAR_BYTES,
    INTER_SEMIBOLD_BYTES,
    SPACE_GROTESK_REGULAR_BYTES,
    SPACE_GROTESK_MEDIUM_BYTES,
    SPACE_GROTESK_SEMIBOLD_BYTES,
    SPACE_GROTESK_BOLD_BYTES,
    JETBRAINS_MONO_REGULAR_BYTES,
    JETBRAINS_MONO_MEDIUM_BYTES,
    JETBRAINS_MONO_SEMIBOLD_BYTES,
    LUCIDE_BYTES,
];

pub const SANS: Font = font(FontFamily::Sans, FontWeight::Normal);
pub const LUCIDE: Font = Font::with_name("lucide");

#[must_use]
pub const fn mono(weight: FontWeight) -> Font {
    font(FontFamily::Mono, weight)
}

#[must_use]
pub const fn display(weight: FontWeight) -> Font {
    font(FontFamily::Display, weight)
}

/// Registers the embedded toolkit fonts with iced's global font system once
/// per process.
///
/// # Errors
/// Returns an error if the global font system lock is poisoned.
#[cfg(any(test, feature = "mock", feature = "capture"))]
pub fn load_once() -> Result<(), String> {
    static LOADED: std::sync::Once = std::sync::Once::new();
    let mut fonts = iced::advanced::graphics::text::font_system()
        .write()
        .map_err(|error| format!("iced font system lock: {error}"))?;
    LOADED.call_once(|| {
        for bytes in FONT_BYTES {
            fonts.load_font(std::borrow::Cow::Borrowed(bytes));
        }
    });
    Ok(())
}
