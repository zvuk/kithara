use std::collections::BTreeMap;

use kithara_ui_shaping::FontFamily;
use serde::{Deserialize, Serialize};

use super::{
    blanket::{FramePatch, Frames, Roles, TextRolePatch},
    controls::{
        BipolarKnobPatch, BipolarKnobSkin, ButtonPatch, ButtonSkin, CellPatch, CellSkin,
        CheckboxPatch, CheckboxSkin, ChipPatch, ChipSkin, CrossfaderPatch, CrossfaderSkin,
        DeckTagPatch, DeckTagSkin, DualRingKnobPatch, DualRingKnobSkin, FaderPatch, FaderSkin,
        KnobPatch, KnobSkin, MenuPatch, MenuSkin, NavPatch, NavSkin, PortalMapPatch, PortalMapSkin,
        RangePatch, RangeSkin, ReadoutPatch, ReadoutSkin, RouteBarPatch, RouteBarSkin,
        SegmentedPatch, SegmentedSkin, SelectPatch, SelectSkin, StatusDotPatch, StatusDotSkin,
        SwatchPatch, SwatchSkin, TabLargePatch, TabLargeSkin, TextPatch, TextSkin, TogglePatch,
        ToggleSkin, VisPatch, VisSkin, VuStereoPatch, VuStereoSkin, VuVerticalPatch,
        VuVerticalSkin,
    },
    custom::{CustomDoc, CustomPatch},
    palette::{PaletteDoc, PalettePatch},
    panels::{
        DeckPatch, DeckSkin, DividerPatch, DividerSkin, DragPatch, DragSkin, GlobalBarPatch,
        GlobalBarSkin, LayoutPreviewPatch, LayoutPreviewSkin, MeterPatch, MeterSkin, ModalPatch,
        ModalSkin, PopPatch, PopSkin, TablePatch, TableSkin, TelemetryPatch, TelemetrySkin,
        TreePatch, TreeSkin, WavePatch, WaveSkin,
    },
    pictures::{IconDoc, PictureDoc, PicturePatch, rebase_sources},
    primitives::{
        ChromePatch, ChromeSkin, LayoutPatch, LayoutSkin, ScrollPatch, ScrollSkin, WindowPatch,
        WindowSkin,
    },
};
#[cfg(feature = "render")]
use crate::render::picture::library::ResolvedPictures;
use crate::{
    doc::ron_io,
    envelope::{self, DocKind},
    error::UiDocError,
    ids::{DocId, SourceUri},
    source::{Limits, SourceResolver},
};

/// Every section a skin document declares, defined once and expanded as needed.
/// Covers the full document, a patch skin overlay, and the resolved skin a
/// renderer reads.
macro_rules! skin_sections {
    ($expand:ident) => {
        $expand! {
            bipolar_knob: BipolarKnobSkin => BipolarKnobPatch,
            dual_ring_knob: DualRingKnobSkin => DualRingKnobPatch,
            route_bar: RouteBarSkin => RouteBarPatch,
            button: ButtonSkin => ButtonPatch,
            cell: CellSkin => CellPatch,
            checkbox: CheckboxSkin => CheckboxPatch,
            chip: ChipSkin => ChipPatch,
            chrome: ChromeSkin => ChromePatch,
            crossfader: CrossfaderSkin => CrossfaderPatch,
            deck: DeckSkin => DeckPatch,
            deck_tag: DeckTagSkin => DeckTagPatch,
            divider: DividerSkin => DividerPatch,
            drag: DragSkin => DragPatch,
            fader: FaderSkin => FaderPatch,
            global_bar: GlobalBarSkin => GlobalBarPatch,
            knob: KnobSkin => KnobPatch,
            layout_preview: LayoutPreviewSkin => LayoutPreviewPatch,
            layout: LayoutSkin => LayoutPatch,
            menu: MenuSkin => MenuPatch,
            meter: MeterSkin => MeterPatch,
            modal: ModalSkin => ModalPatch,
            nav: NavSkin => NavPatch,
            pop: PopSkin => PopPatch,
            portal_map: PortalMapSkin => PortalMapPatch,
            range: RangeSkin => RangePatch,
            readout: ReadoutSkin => ReadoutPatch,
            segmented: SegmentedSkin => SegmentedPatch,
            select: SelectSkin => SelectPatch,
            status_dot: StatusDotSkin => StatusDotPatch,
            scroll: ScrollSkin => ScrollPatch,
            swatch: SwatchSkin => SwatchPatch,
            tab_large: TabLargeSkin => TabLargePatch,
            telemetry: TelemetrySkin => TelemetryPatch,
            text: TextSkin => TextPatch,
            toggle: ToggleSkin => TogglePatch,
            table: TableSkin => TablePatch,
            tree: TreeSkin => TreePatch,
            vis: VisSkin => VisPatch,
            vu_stereo: VuStereoSkin => VuStereoPatch,
            vu_vertical: VuVerticalSkin => VuVerticalPatch,
            wave: WaveSkin => WavePatch,
            window: WindowSkin => WindowPatch,
        }
    };
}

macro_rules! define_skin_doc {
    ($($field:ident: $section:ident => $patch:ident,)*) => {
        #[derive(Clone, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
        #[serde(deny_unknown_fields)]
        #[non_exhaustive]
        pub struct SkinDoc {
            /// What this skin dresses the extensions a document places in, by
            /// kind. The toolkit owns no section for content it does not draw,
            /// so this is the only thing a skin can say about one.
            #[skin(skip_frames, skip_roles)]
            pub custom: CustomDoc,
            #[skin(skip_frames, skip_roles)]
            pub id: DocId,
            #[skin(skip_frames, skip_roles)]
            pub palette: PaletteDoc,
            #[skin(skip_frames, skip_roles)]
            pub pictures: PictureDoc,
            #[cfg(feature = "render")]
            #[serde(skip)]
            #[skin(skip_frames, skip_roles)]
            pub(crate) resolved: ResolvedPictures,
            #[serde(default)]
            #[skin(skip_frames, skip_roles)]
            pub icons: BTreeMap<String, IconDoc>,
            /// Named Lottie JSON sources owned by this skin.
            #[serde(default)]
            #[skin(skip_frames, skip_roles)]
            pub artworks: BTreeMap<String, String>,
            /// Font files replacing a style family in this skin. Paths stand
            /// beside the declaring skin; one variable font or static faces
            /// can supply the family's weights.
            #[serde(default)]
            #[skin(skip_frames, skip_roles)]
            pub fonts: BTreeMap<FontFamily, Vec<String>>,
            #[skin(skip_frames, skip_roles)]
            pub schema: String,
            #[skin(skip_frames, skip_roles)]
            pub version: u32,
            /// What this skin restates for one control instance, by the path
            /// the document gave it. A control the skin never names wears the
            /// sections below unchanged.
            #[serde(default)]
            #[skin(skip_frames, skip_roles)]
            pub overrides: BTreeMap<String, SkinLayer>,
            $(pub $field: $section,)*
        }

        /// What a skin restates without saying whose skin it is: the blankets
        /// and the sections, each optional. A patch is this plus an identity;
        /// an override is this aimed at one control.
        #[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
        #[serde(deny_unknown_fields)]
        #[non_exhaustive]
        pub struct SkinLayer {
            /// Restated over every frame the layer reaches, before its own
            /// sections are applied.
            #[serde(default)]
            pub frames: Option<FramePatch>,
            /// Restated over every typographic role, on the same terms.
            #[serde(default)]
            pub text_roles: Option<TextRolePatch>,
            $(#[serde(default)] pub $field: Option<$patch>,)*
        }

        impl SkinLayer {
            fn apply_shared(&self, target: &mut (impl Frames + Roles)) {
                if let Some(frames) = self.frames {
                    target.each_frame(&mut |frame| frames.apply(frame));
                }
                if let Some(roles) = self.text_roles {
                    target.each_role(&mut |role| roles.apply(role));
                }
            }

            pub(crate) fn apply(self, doc: &mut SkinDoc) {
                self.apply_shared(doc);
                $(if let Some(section) = self.$field {
                    doc.$field.patch(section);
                })*
            }
        }

        /// What one skin restates of another: any section, any field, and
        /// nothing it does not name. The envelope is not optional - a patch
        /// is a document of its own, with its own identity.
        #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
        #[serde(deny_unknown_fields)]
        #[non_exhaustive]
        pub struct SkinPatch {
            /// The skin this one is written over, relative to its own origin.
            #[serde(default)]
            pub base: Option<String>,
            pub id: DocId,
            pub schema: String,
            pub version: u32,
            #[serde(default)]
            pub custom: Option<CustomPatch>,
            #[serde(default)]
            pub palette: Option<PalettePatch>,
            #[serde(default)]
            pub pictures: Option<PicturePatch>,
            #[serde(default)]
            pub icons: Option<BTreeMap<String, IconDoc>>,
            #[serde(default)]
            pub artworks: Option<BTreeMap<String, String>>,
            #[serde(default)]
            pub fonts: Option<BTreeMap<FontFamily, Vec<String>>>,
            /// Restated over every frame the skin inherits, before its own
            /// sections are applied.
            #[serde(default)]
            pub frames: Option<FramePatch>,
            /// Restated over every typographic role, on the same terms.
            #[serde(default)]
            pub text_roles: Option<TextRolePatch>,
            /// Control instances this skin dresses differently from the ones
            /// it inherits. An entry is restated whole: it replaces whatever
            /// the base said about that path rather than merging with it.
            #[serde(default)]
            pub overrides: Option<BTreeMap<String, SkinLayer>>,
            $(#[serde(default)] pub $field: Option<$patch>,)*
        }

        impl SkinDoc {
            pub(crate) fn apply(&mut self, patch: SkinPatch) {
                self.id = patch.id;
                self.schema = patch.schema;
                self.version = patch.version;
                if let Some(palette) = patch.palette {
                    self.palette.patch(palette);
                }
                if let Some(custom) = patch.custom {
                    self.custom.patch(custom);
                }
                if let Some(pictures) = patch.pictures {
                    self.pictures.patch(pictures);
                }
                if let Some(icons) = patch.icons {
                    self.icons.extend(icons);
                }
                if let Some(artworks) = patch.artworks {
                    self.artworks.extend(artworks);
                }
                if let Some(fonts) = patch.fonts {
                    self.fonts.extend(fonts);
                }
                if let Some(overrides) = patch.overrides {
                    self.overrides.extend(overrides);
                }
                SkinLayer {
                    frames: patch.frames,
                    text_roles: patch.text_roles,
                    $($field: patch.$field,)*
                }
                .apply(self);
            }
        }
    };
}

pub(crate) use skin_sections;

skin_sections!(define_skin_doc);

/// Parses and validates a complete skin document.
///
/// # Errors
/// Returns [`UiDocError`] when the envelope, body, or palette is invalid.
pub fn parse_skin(text: &str, origin: &SourceUri) -> Result<SkinDoc, UiDocError> {
    let mut document: SkinDoc = envelope::parse_doc(text, origin, DocKind::Skin)?;
    document.validate_sections(origin)?;
    rebase_doc_sources(&mut document, origin)?;
    Ok(document)
}

/// Parses a skin that restates only part of `base`.
///
/// A skin document names every field it declares. A patch names only what it
/// changes and inherits the rest from its base. This lets a palette or control
/// change without copying six hundred values.
///
/// # Errors
/// Returns [`UiDocError`] when the envelope, body, or resulting palette is
/// invalid.
pub fn parse_skin_over(
    base: &SkinDoc,
    text: &str,
    origin: &SourceUri,
) -> Result<SkinDoc, UiDocError> {
    let mut patch: SkinPatch = envelope::parse_doc(text, origin, DocKind::Skin)?;
    rebase_patch_sources(&mut patch, origin)?;
    let mut document = base.clone();
    document.apply(patch);
    document.validate_sections(origin)?;
    Ok(document)
}

fn rebase_doc_sources(document: &mut SkinDoc, origin: &SourceUri) -> Result<(), UiDocError> {
    document.pictures.rebase(origin)?;
    rebase_sources(
        document.icons.values_mut().map(|icon| &mut icon.source),
        origin,
    )?;
    rebase_sources(document.artworks.values_mut(), origin)?;
    rebase_sources(document.fonts.values_mut().flatten(), origin)?;
    Ok(())
}

fn rebase_patch_sources(patch: &mut SkinPatch, origin: &SourceUri) -> Result<(), UiDocError> {
    if let Some(pictures) = patch.pictures.as_mut() {
        pictures.rebase(origin)?;
    }
    if let Some(icons) = patch.icons.as_mut() {
        rebase_sources(icons.values_mut().map(|icon| &mut icon.source), origin)?;
    }
    if let Some(artworks) = patch.artworks.as_mut() {
        rebase_sources(artworks.values_mut(), origin)?;
    }
    if let Some(fonts) = patch.fonts.as_mut() {
        rebase_sources(fonts.values_mut().flatten(), origin)?;
    }
    Ok(())
}

/// Validates one section as the skin states it and as each override dresses it.
macro_rules! validate_dressed {
    ($skin:ident, $section:ident, $($context:expr),+) => {
        $skin.$section.validate($($context),+)?;
        for layer in $skin.overrides.values() {
            let mut dressed = $skin.$section;
            layer.apply_shared(&mut dressed);
            if let Some(patch) = layer.$section {
                dressed.patch(patch);
            }
            dressed.validate($($context),+)?;
        }
    };
}

impl SkinDoc {
    pub(crate) fn validate_sections(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        self.palette.validate(origin)?;
        self.custom.validate(origin)?;
        validate_dressed!(self, wave, &self.palette, origin);
        validate_dressed!(self, scroll, origin);
        validate_dressed!(self, knob, origin);
        validate_dressed!(self, bipolar_knob, origin);
        validate_dressed!(self, route_bar, origin);
        validate_dressed!(self, dual_ring_knob, origin);
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct SkinLineage {
    #[serde(default)]
    base: Option<String>,
}

/// Loads a skin and every skin it is written over, newest last.
///
/// A skin that names no base is a whole document. A skin that names a base
/// restates only changes, so a theme ships a few colours instead of six hundred
/// unchanged values.
///
/// # Errors
/// Returns [`UiDocError`] when a document in the chain is missing, invalid, or
/// the chain is longer than `limits.max_depth`.
pub fn load_skin(
    resolver: &dyn SourceResolver,
    rel: &str,
    limits: &Limits,
) -> Result<SkinDoc, UiDocError> {
    load_over(resolver, None, rel, 0, limits)
}

fn load_over(
    resolver: &dyn SourceResolver,
    base: Option<&SourceUri>,
    rel: &str,
    depth: usize,
    limits: &Limits,
) -> Result<SkinDoc, UiDocError> {
    let loaded = resolver.load(base, rel)?;
    if depth > limits.max_depth {
        return Err(UiDocError::DepthExceeded {
            depth,
            origin: loaded.uri,
            max: limits.max_depth,
        });
    }
    let lineage: SkinLineage =
        ron_io::options()
            .from_str(&loaded.text)
            .map_err(|source| UiDocError::Syntax {
                origin: loaded.uri.clone(),
                source: Box::new(source),
            })?;
    match lineage.base {
        None => parse_skin(&loaded.text, &loaded.uri),
        Some(parent) => {
            let base = load_over(resolver, Some(&loaded.uri), &parent, depth + 1, limits)?;
            parse_skin_over(&base, &loaded.text, &loaded.uri)
        }
    }
}
