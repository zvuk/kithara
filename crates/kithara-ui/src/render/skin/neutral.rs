use std::collections::BTreeMap;

use kithara_platform::sync::Arc;

use crate::{
    compile::{CompiledUi, compile},
    error::UiDocError,
    ids::SourceUri,
    registry::EndpointRegistry,
    render::{
        picture::{Pictures, Sheet},
        skin::{CustomSkin, CustomSkins},
        theme::RenderPalette,
    },
    shaping::{FontPolicy, TextResources},
    skin::{
        ButtonSkin, CellSkin, CheckboxSkin, ChipSkin, ChromeSkin, CrossfaderSkin, DeckSkin,
        DeckTagSkin, DividerSkin, DragSkin, FaderSkin, GlobalBarSkin, KnobSkin, LayoutPreviewSkin,
        LayoutSkin, MenuSkin, MeterSkin, ModalSkin, NavSkin, PopSkin, PortalMapSkin, RangeSkin,
        ReadoutSkin, ScrollSkin, SegmentedSkin, SelectSkin, SkinDoc, StatusDotSkin, SwatchSkin,
        TabLargeSkin, TableSkin, TelemetrySkin, TextSkin, ToggleSkin, TreeSkin, VisSkin,
        VuStereoSkin, VuVerticalSkin, WaveSkin, WindowSkin, skin_sections,
    },
    source::{SourceResolver, UiConfig},
    text::TextDoc,
    view,
};

#[cfg(any(test, feature = "iced", feature = "masonry"))]
mod wave_tones {
    use crate::{
        doc::skin::tones::oklch::derive_band_tones, draw::Rgba, render::theme::RenderPalette,
        skin::WaveSkin,
    };

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) struct WaveBandTones {
        pub(crate) hit: Rgba,
        pub(crate) line: Rgba,
        pub(crate) shape: Rgba,
    }

    impl WaveBandTones {
        pub(crate) const fn new(shape: Rgba, line: Rgba, hit: Rgba) -> Self {
            Self { hit, line, shape }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) struct WaveTones {
        pub(crate) high: WaveBandTones,
        pub(crate) high_mid: WaveBandTones,
        pub(crate) low: WaveBandTones,
        pub(crate) low_mid: WaveBandTones,
        pub(crate) mid: WaveBandTones,
    }

    impl WaveTones {
        pub(crate) fn resolve(palette: &RenderPalette, wave: &WaveSkin) -> Self {
            let resolve_role = |role| {
                let base = palette[role];
                let [shape, line, hit] = derive_band_tones(
                    [base.r, base.g, base.b, base.a],
                    wave.shape_tone,
                    wave.line_tone,
                    wave.hit_tone,
                )
                .map(|[r, g, b, a]| Rgba { a, b, g, r });
                WaveBandTones::new(shape, line, hit)
            };
            Self {
                high: resolve_role(wave.band_high_color),
                high_mid: resolve_role(wave.band_high_mid_color),
                low: resolve_role(wave.band_low_color),
                low_mid: resolve_role(wave.band_low_mid_color),
                mid: resolve_role(wave.band_mid_color),
            }
        }
    }
}

#[cfg(any(test, feature = "iced", feature = "masonry"))]
pub(crate) use wave_tones::{WaveBandTones, WaveTones};

/// The caption painted in the middle of a crossfader's label row.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CrossfaderLabels {
    pub center: String,
}

/// Defines both the resolved skin and its resolution step. One arm per
/// document section lets new sections reach renderers from one
/// declaration.
macro_rules! define_skin {
    ($($field:ident: $section:ident => $patch:ident,)*) => {
        /// Resolved skin consumed by renderers.
        #[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
        #[non_exhaustive]
        #[fieldwork(opt_in, get)]
        pub struct Skin {
            pub palette: Arc<RenderPalette>,
            pub crossfader_labels: CrossfaderLabels,
            pub table_footer_rows: String,
            pub tree_search_placeholder: String,
            $(pub $field: $section,)*
            #[cfg(any(test, feature = "iced", feature = "masonry"))]
            pub(crate) wave_tones: WaveTones,
            custom: Arc<CustomSkins>,
            pictures: Arc<Pictures>,
            pub(crate) text_resources: Arc<TextResources>,
            /// The document this skin resolved from. Hosts compile pages
            /// against it because skin values drive both sizing and paint.
            #[field(get)]
            document: Arc<SkinDoc>,
            /// The skin each named control instance wears instead of this one,
            /// resolved here rather than every frame. Everything but the
            /// sections is shared with this skin, so an override costs its
            /// own numbers and nothing else.
            overrides: BTreeMap<Box<str>, Skin>,
        }

        impl Skin {
            /// Resolves a parsed document under an explicit font policy.
            ///
            /// The resolver is the one the document was loaded through: a skin
            /// names its pictures, and resolving it is what reads them.
            ///
            /// # Errors
            /// Returns [`UiDocError`] when a palette value, embedded font or
            /// named picture is invalid, or [`UiDocError::UnknownTextKey`] when
            /// `catalog` is missing a caption.
            pub fn resolve_with_font_policy(
                mut document: SkinDoc,
                catalog: &TextDoc,
                origin: &SourceUri,
                resolver: &dyn SourceResolver,
                font_policy: FontPolicy,
            ) -> Result<Self, UiDocError> {
                document.validate_sections(origin)?;
                let palette = RenderPalette::resolve(&document.palette, origin)?;
                let pictures = match document.resolved.0.take() {
                    Some(pictures) => pictures,
                    None => Arc::new(Pictures::load(&document.pictures, &document.artworks, origin, resolver)?),
                };
                document.resolved.0 = Some(Arc::clone(&pictures));
                #[cfg(any(test, feature = "iced", feature = "masonry"))]
                let wave_tones = WaveTones::resolve(&palette, &document.wave);
                let base = Self {
                    #[cfg(any(test, feature = "iced", feature = "masonry"))]
                    wave_tones,
                    custom: Arc::new(CustomSkins::resolve(&document.custom, &palette, origin)?),
                    pictures,
                    palette: Arc::new(palette),
                    crossfader_labels: CrossfaderLabels {
                        center: text_field(catalog, "crossfader.center_label", origin)?,
                    },
                    table_footer_rows: text_field(catalog, "table.footer_rows", origin)?,
                    tree_search_placeholder: text_field(catalog, "tree.search_placeholder", origin)?,
                    $($field: document.$field,)*
                    text_resources: Arc::new(load_text_resources(&document, font_policy, origin, resolver)?),
                    document: Arc::new(document),
                    overrides: BTreeMap::new(),
                };
                let overrides = base
                    .document
                    .overrides
                    .iter()
                    .map(|(path, layer)| {
                        let mut document = (*base.document).clone();
                        document.resolved.0 = Some(Arc::clone(&base.pictures));
                        document.overrides.clear();
                        layer.clone().apply(&mut document);
                        #[cfg(any(test, feature = "iced", feature = "masonry"))]
                        let wave_tones = WaveTones::resolve(&base.palette, &document.wave);
                        let dressed = Self {
                            #[cfg(any(test, feature = "iced", feature = "masonry"))]
                            wave_tones,
                            $($field: document.$field,)*
                            document: Arc::new(document),
                            ..base.clone()
                        };
                        (Box::from(path.as_str()), dressed)
                    })
                    .collect();
                Ok(Self { overrides, ..base })
            }
        }
    };
}

skin_sections!(define_skin);

fn load_text_resources(
    document: &SkinDoc,
    policy: FontPolicy,
    origin: &SourceUri,
    resolver: &dyn SourceResolver,
) -> Result<TextResources, UiDocError> {
    let mut fonts = BTreeMap::new();
    for (&family, files) in &document.fonts {
        let bytes = files
            .iter()
            .map(|path| resolver.bytes(None, path).map(|loaded| loaded.bytes))
            .collect::<Result<Vec<_>, _>>()?;
        fonts.insert(family, bytes);
    }
    TextResources::with_fonts(policy, fonts).map_err(|source| UiDocError::Font {
        origin: origin.clone(),
        source,
    })
}

impl Skin {
    /// A skin-owned Lottie, or one of the toolkit's shipped artworks.
    #[must_use]
    pub fn artwork(&self, name: &str) -> Option<&Arc<crate::lottie::Artwork>> {
        self.pictures
            .artwork(name)
            .or_else(|| crate::lottie::builtin_artwork(name))
    }

    /// The skin one control instance wears.
    ///
    /// A skin dresses a control by kind; an override dresses one instance the
    /// document named, and everything the override leaves alone is still the
    /// skin's. A path the skin never names is this skin, so asking is always
    /// safe and never copies.
    #[must_use]
    pub fn at(&self, path: &str) -> &Self {
        self.overrides.get(path).unwrap_or(self)
    }

    /// What this skin dresses one extension kind in.
    ///
    /// Unnamed kinds get empty styling instead of failing. Apps register
    /// extensions independently of skins. Each extension chooses what to
    /// draw when unstyled.
    #[must_use]
    pub fn custom(&self, kind: &str) -> &CustomSkin {
        self.custom.kind(kind).unwrap_or(&EMPTY_DRESS)
    }

    /// What the skin's own document calls it, which is how anything offering a
    /// choice of skins tells one from another.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.document.id.0
    }

    fn install_pictures(&mut self, pictures: &Arc<Pictures>) {
        self.pictures = Arc::clone(pictures);
        Arc::make_mut(&mut self.document).resolved.0 = Some(Arc::clone(pictures));
    }

    /// Resolves a parsed document into neutral colors, render metrics and the
    /// pictures it names, pulling the crossfader, tree search and table footer
    /// captions from `catalog`.
    ///
    /// # Errors
    /// Returns [`UiDocError`] when a palette value, embedded font or named
    /// picture is invalid, or [`UiDocError::UnknownTextKey`] when `catalog` is
    /// missing one of those captions.
    pub fn resolve(
        document: SkinDoc,
        catalog: &TextDoc,
        origin: &SourceUri,
        resolver: &dyn SourceResolver,
    ) -> Result<Self, UiDocError> {
        Self::resolve_with_font_policy(document, catalog, origin, resolver, FontPolicy::System)
    }

    /// Resolves a skin and its first layout. Control images receive state and backend
    /// diagnostics. All other declarations pass the same checks as a standalone skin.
    ///
    /// # Errors
    /// Returns the first layout, control image or skin error.
    pub fn resolve_for_layout(
        mut document: SkinDoc,
        catalog: &TextDoc,
        origin: &SourceUri,
        resolver: &dyn SourceResolver,
        entry: &str,
        endpoints: &dyn EndpointRegistry,
        config: &UiConfig,
    ) -> Result<(Self, CompiledUi), UiDocError> {
        document.resolved.0 = Some(Arc::new(Pictures::default()));
        let mut skin = Self::resolve(document, catalog, origin, resolver)?;
        let ui = compile(
            entry,
            resolver,
            endpoints,
            skin.document(),
            catalog,
            config,
            &view::EMPTY,
        )?;
        let pictures = Arc::new(ui.art.assets.pictures.clone().complete(
            &skin.document.pictures,
            &skin.document.artworks,
            origin,
            resolver,
        )?);
        for layer in skin.overrides.values_mut() {
            layer.install_pictures(&pictures);
        }
        skin.install_pictures(&pictures);
        Ok((skin, ui))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn same_revision(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.document, &other.document)
    }

    /// The picture one name means in this skin, cut into its frames.
    ///
    /// A name this skin carries nothing for draws nothing, which is what an
    /// unbound control does everywhere else.
    #[must_use]
    pub fn sheet(&self, name: &str) -> Option<&Arc<Sheet>> {
        self.pictures.sheet(name)
    }
}

static EMPTY_DRESS: CustomSkin = CustomSkin::EMPTY;

fn text_field(catalog: &TextDoc, key: &str, origin: &SourceUri) -> Result<String, UiDocError> {
    catalog
        .get(key)
        .map(str::to_owned)
        .ok_or_else(|| UiDocError::UnknownTextKey {
            origin: origin.clone(),
            key: key.to_owned(),
            path: format!("skin.{key}"),
        })
}
