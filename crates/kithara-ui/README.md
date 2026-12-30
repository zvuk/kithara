<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-ui.svg)](https://crates.io/crates/kithara-ui)
[![docs.rs](https://docs.rs/kithara-ui/badge.svg)](https://docs.rs/kithara-ui)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ui

Serializable modular UI model for kithara: skin, layout, and module documents, registries, and a
compiler producing a normalized UI tree for renderers.

- Documents are RON with a `schema`/`version` envelope. `*.klayout.ron`
  defines a layout preset (split tree of modules). `*.kmodule.ron` defines a
  reusable control module with includes, slots, and bindings. `*.kskin.ron`
  defines palette, typography, geometry, and control metrics.
- Controls deserialize as typed `ControlNode` variants with typed style and format fields;
  bindings reference namespaced engine endpoints resolved through a typed registry at load time.
- `compile` takes the skin document, resolves includes with cycle detection and
  limits, and substitutes `$parameters`. It validates the graph and returns
  `CompiledUi`, or a typed error with the document path.
- The default crate is GUI-toolkit independent and wasm-compatible; renderers consume
  `CompiledUi`. The optional `render` feature converts the skin to iced-facing colors and adds
  shared fonts, icons, events, and read-model contracts. Built-in presets and the complete
  default skin live in `assets/`.
- A skin can register its own TrueType/OpenType faces with
  `fonts: {Sans: ["fonts/regular.ttf", "fonts/bold.ttf"]}`. Paths are relative to
  the declaring skin; a variable font can supply all weights in one file. The
  declared families use these bytes for both measurement and painting without
  replacing another skin's embedded fonts.
- A `Scroll` viewport draws a fading thumb (`Plain`) or side ticks (`Rack`).
  Set one skin override with
  `overrides: {"gallery/page": (scroll: (style: Rack))}`.
  A rack moves by rail, wheel or finger on free content. Press it to use
  arrows, page keys, Home and End. Rails block child input. Only plain
  viewports pass the vertical wheel to a parent at the limit.
- Return a `render::ScrollSnap` from `Reads::scroll` at mount for the full
  node path. Set `axis`, ordered `keys` and `SnapMode::Item` or `Page`.
  Apply `UiEvent::Scroll` selections only on `Release` or `Rest` with
  `changed: true`. Each aligned viewport can own one contact.
- Iced and the optional `masonry` host share `render::document` and layout.
  Masonry adds retained widgets, custom content, typed actions, pointer
  capture and native popover and window layers.
- `MasonryHost::with_custom` supplies pointer id, button and click count.
  Hit tests use local paint space. A singular pose cancels capture.
  Ordinary Masonry input has one capture.
- `MasonryRoot::invalidate(path)` requests one redraw. Drive
  `needs_frame` and `complete_frame` from the window. `CustomWidget::repaint`
  runs only on request.

## Usage

```rust
use kithara_ui::{
    builtin::{skin_doc, text_doc},
    compile::{CompiledNode, compile},
    expand::{ControlSpec, ExpandedNode},
    registry::MapEndpoints,
    skin::ColorRole,
    source::{MemResolver, UiConfig},
    view,
};

fn main() -> Result<(), kithara_ui::error::UiDocError> {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "deck.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "deck",
            root: Module(instance: "deck", source: "deck.kmodule.ron"))"#,
    );
    resolver.insert(
        "deck.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "deck",
            root: Swatch(id: "accent", role: Accent, label: "DECK A"))"#,
    );

    let ui = compile(
        "deck.klayout.ron",
        &resolver,
        &MapEndpoints::default(),
        skin_doc(),
        text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )?;
    let CompiledNode::Module { root, .. } = &ui.root else {
        panic!("expected compiled module root");
    };
    let ExpandedNode::Control { spec: ControlSpec::Swatch { role, label }, .. } = &**root else {
        panic!("expected swatch control");
    };
    assert_eq!(*role, ColorRole::Accent);
    assert_eq!(ui.resolve(*label), "DECK A");
    Ok(())
}
```

## Integration

A skin supplies caller-owned Lottie JSON through its ordinary resolver:

```ron
(schema: "kithara.skin", version: 1, id: "caller",
 artworks: {"caller": "art/picture.json"})
```

Overlays keep asset origins. Pass `skin.document()` to `compile` to reuse
decoded sheets and animations. `Skin::artwork` returns an `Option`.
With `render`, unknown Lottie names give `UiDocError::UnknownArtwork`.

Use `Skin::resolve_for_layout` to validate the first layout and skin together.
It reports the control path, state and backend for invalid control images.
Standalone `Skin::resolve` checks all declarations without layout context.

Set `UiConfig.art_backend` before compilation. Iced's `tree::try_render`
returns `Unsupported` before mount for incompatible images.
Use a label and `art: (normal: Icon(Play), active: Icon(Pause))`.
Priority is disabled, pressed, active, normal. `Segmented` writes keys
for images and indices for strings.

The Iced drawing adapter preserves linear interpolation, coincident stops and
premultiplied opacity with native vertex-colour meshes. Geometry is prepared
before caching, so unchanged controls reuse it without retessellation.

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ui).

Register `render::custom::TwoAxis` with `CustomKinds::with`. Map `PairAction`
to host events for a rectangle or semicircle. Drag to preview, release to
commit. Escape or capture loss cancels. Space switches axes. Arrows step.
