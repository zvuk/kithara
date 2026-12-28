use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    draw::Unsupported,
    error::UiDocError,
    ids::SourceUri,
    module::{ArtRef, ArtState},
    registry::MapEndpoints,
    render::{ArtBackend, ArtError, ArtFailure},
    skin::{SkinDoc, parse_skin_over},
    source::{MemResolver, UiConfig},
    view,
};

const SVG: &str =
    r#"<svg viewBox="0 0 8 8"><path fill-rule="evenodd" d="M0 0H8V8H0Z M2 2H6V6H2Z"/></svg>"#;

fn iced() -> UiConfig {
    UiConfig::builder().art_backend(ArtBackend::Iced).build()
}

fn overlay(base: &SkinDoc, fields: &str) -> Result<SkinDoc, UiDocError> {
    parse_skin_over(
        base,
        &format!(r#"(schema: "kithara.skin", version: 1, id: "art", {fields})"#),
        &SourceUri("theme/skin.ron".into()),
    )
}

fn load(root: &str, skin: &SkinDoc, config: &UiConfig) -> Result<CompiledUi, UiDocError> {
    load_with(root, skin, config, |_| {})
}

fn load_with(
    root: &str,
    skin: &SkinDoc,
    config: &UiConfig,
    add: impl FnOnce(&mut MemResolver),
) -> Result<CompiledUi, UiDocError> {
    let mut resolver = MemResolver::default();
    add(&mut resolver);
    resolver.insert("theme/face.svg", SVG);
    resolver.insert(
        "layout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "demo",
            root: Module(instance: "demo", source: "module.ron"))"#,
    );
    resolver.insert(
        "module.ron",
        &format!(r#"(schema: "kithara.module", version: 1, id: "demo", root: {root})"#),
    );
    compile(
        "layout.ron",
        &resolver,
        &MapEndpoints::default(),
        skin,
        builtin::text_doc(),
        config,
        &view::EMPTY,
    )
}

fn refused(error: UiDocError, state: ArtState) -> ArtError {
    let UiDocError::ControlArt(error) = error else {
        panic!("{error:?}");
    };
    assert_eq!(error.origin.0, "module.ron");
    assert_eq!(error.path, "demo/go");
    assert_eq!(error.backend, ArtBackend::Iced);
    assert_eq!(error.state, state);
    *error
}

fn button(pressed: &str) -> String {
    format!(r#"Button(id: "go", label: "Go", art: (normal: Icon(Play), pressed: {pressed}))"#)
}

#[kithara::test]
#[case::outline(r#"Outline("missing")"#)]
#[case::sprite(r#"Sprite(sheet: "missing", frame: 0)"#)]
#[case::animation(r#"Artwork("missing")"#)]
fn a_missing_pressed_asset_fails_at_load(#[case] reference: &str) {
    let error = load(&button(reference), builtin::skin_doc(), &iced()).unwrap_err();
    let error = refused(error, ArtState::Pressed);
    assert!(matches!(error.source, ArtFailure::Missing));
    assert!(matches!(error.asset,
        ArtRef::Artwork(name) | ArtRef::Outline(name) | ArtRef::Sprite { sheet: name, .. } if name == "missing"));
}

#[kithara::test]
fn an_illegal_frame_does_not_wrap() {
    let skin = overlay(
        builtin::skin_doc(),
        r#"pictures: {"sheet": (source: "strip.png", columns: 2, rows: 1)}"#,
    )
    .unwrap();
    let error = load(
        &button(r#"Sprite(sheet: "sheet", frame: 2)"#),
        &skin,
        &iced(),
    )
    .unwrap_err();
    assert!(matches!(
        refused(error, ArtState::Pressed).source,
        ArtFailure::Frame { frame: 2, count: 2 }
    ));
}

#[kithara::test]
fn duplicate_segment_keys_fail_at_load() {
    let root = r#"Segmented(id: "go", segments: [
        (key: "x", label: "First", art: (normal: Icon(Play))),
        (key: "x", label: "Next", art: (normal: Icon(Pause)))])"#;
    let error = load(root, builtin::skin_doc(), &iced()).unwrap_err();
    assert!(
        matches!(refused(error, ArtState::Normal).source, ArtFailure::Key { key } if key == "x")
    );
}

#[kithara::test]
fn iced_refuses_a_radial_press_and_keeps_the_prior_overlay() {
    let base = overlay(
        builtin::skin_doc(),
        r#"icons: {"face": (source: "face.svg", paint: Solid((255, 0, 0, 255)))}"#,
    )
    .unwrap();
    let root = button(r#"Outline("face")"#);
    let config = iced();
    let installed = load(&root, &base, &config).unwrap();
    let radial = overlay(&base, r#"icons: {"face": (source: "face.svg", paint: Radial(inner: (255, 0, 0, 255), outer: (0, 0, 255, 255)))}"#).unwrap();
    let error = load(&root, &radial, &config).unwrap_err();
    let error = refused(error, ArtState::Pressed);
    assert_eq!(error.asset, ArtRef::Outline("face".into()));
    assert!(matches!(
        error.source,
        ArtFailure::Unsupported(Unsupported::RadialGradient)
    ));
    let vello = UiConfig::builder().art_backend(ArtBackend::Vello).build();
    assert!(load(&root, &radial, &vello).is_ok());
    assert_eq!(installed.size, load(&root, &base, &config).unwrap().size);
}

#[kithara::test]
#[case::fill_rule(r#"<svg viewBox="0 0 4 4"><path fill-rule="odd" d="M0 0L1 2Z"/></svg>"#)]
#[case::bounds(r#"<svg viewBox="0 0 4 4"><path d="M0 0L5 2Z"/></svg>"#)]
#[case::view_box(r#"<svg viewBox="0 0 0 0"><path d="M0 0L1 2Z"/></svg>"#)]
fn malformed_disabled_outlines_refuse_the_whole_revision(#[case] svg: &str) {
    let skin = overlay(
        builtin::skin_doc(),
        r#"icons: {"bad": (source: "bad.svg", paint: Solid((1,2,3,255)))}"#,
    )
    .unwrap();
    let root = r#"Button(id:"go", label:"Go", art:(normal:Icon(Play), disabled:Outline("bad")))"#;
    let error = load_with(root, &skin, &iced(), |resolver| {
        resolver.insert("theme/bad.svg", svg);
    })
    .unwrap_err();
    assert!(matches!(
        refused(error, ArtState::Disabled).source,
        ArtFailure::Outline(_)
    ));
}

#[kithara::test]
fn an_animation_uses_the_declaring_skin_origin_across_overlays() {
    let base = parse_skin_over(
        builtin::skin_doc(),
        r#"(schema:"kithara.skin", version:1, id:"base", artworks:{"pulse":"clip.json"})"#,
        &SourceUri("base/skin.ron".into()),
    )
    .unwrap();
    let skin = overlay(&base, "").unwrap();
    let root = button(r#"Artwork("pulse")"#);
    let config = iced();
    let error = load_with(&root, &skin, &config, |resolver| {
        resolver.insert_bytes("base/clip.json", b"invalid");
    })
    .unwrap_err();
    assert!(matches!(
        refused(error, ArtState::Pressed).source,
        ArtFailure::Artwork(_)
    ));
    let ui = load_with(&root, &skin, &config, |resolver| {
        resolver.insert_bytes("base/clip.json", include_bytes!("../fixtures/artwork.json"));
    })
    .unwrap();
    assert!(ui.animates);
}

#[kithara::test]
fn normal_is_mandatory_and_an_absolute_outline_is_invalid() {
    assert!(matches!(
        load(
            r#"Button(id:"go",label:"Go",art:(active:Icon(Play)))"#,
            builtin::skin_doc(),
            &iced()
        ),
        Err(UiDocError::Syntax { .. })
    ));
    assert!(matches!(
        overlay(
            builtin::skin_doc(),
            r#"icons: {"bad": (source: "/bad.svg", paint: Solid((0,0,0,255)))}"#
        ),
        Err(UiDocError::RootEscape { .. })
    ));
}

#[kithara::test]
fn an_oversized_pressed_outline_is_rejected_before_parsing() {
    let skin = overlay(
        builtin::skin_doc(),
        r#"icons: {"large": (source: "large.svg", paint: Solid((1,2,3,255)))}"#,
    )
    .unwrap();
    let config = iced();
    let svg = " ".repeat(config.limits.max_bytes + 1);
    let error = load_with(&button(r#"Outline("large")"#), &skin, &config, |resolver| {
        resolver.insert("theme/large.svg", &svg);
    })
    .unwrap_err();
    assert!(matches!(
        refused(error, ArtState::Pressed).source,
        ArtFailure::Limit
    ));
}

#[kithara::test]
fn a_malformed_sprite_identifies_its_active_state() {
    let skin = overlay(
        builtin::skin_doc(),
        r#"pictures: {"sheet": (source: "bad.png", columns: 1, rows: 1)}"#,
    )
    .unwrap();
    let root = r#"Toggle(id:"go",label:"Switch",art:(normal:Icon(Play),active:Sprite(sheet:"sheet",frame:0)))"#;
    let error = load_with(root, &skin, &iced(), |resolver| {
        resolver.insert_bytes("theme/bad.png", b"NOT A PNG");
    })
    .unwrap_err();
    assert!(matches!(
        refused(error, ArtState::Active).source,
        ArtFailure::Sheet(_)
    ));
}
