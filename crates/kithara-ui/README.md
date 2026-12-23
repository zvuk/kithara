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
- A `Scroll` node is one bounded viewport, and the skin selects its look.
  `scroll.style: Plain` draws one thumb that fades. `Rack` draws a fixed column
  of ticks over each side edge and lights the ticks that show the position. An
  override at the path of the node dresses one viewport:
  `overrides: {"gallery/page": (scroll: (style: Rack))}`.
- Either rail, the wheel, or a finger on free content moves a rack. After a
  press in it, so do the arrow, page, Home and End keys. A rack keeps the
  vertical wheel at its limits, but a plain viewport passes it to its parent.
  The content under a rail gets no press and no wheel.
- `render::document` is the toolkit-neutral document fold. The iced render tree
  implements it for the existing app. The optional `masonry` feature mounts the
  same document and neutral solver into retained Masonry widgets. It adds a
  custom-content seam, typed actions, portable pointer capture, and native
  popover/window layers.
- Custom content installed with `MasonryHost::with_custom` receives each pointer
  with its id, button, and click count. Hit testing uses local paint space under
  any invertible object pose. Non-invertible poses are refused, and held
  gestures are cancelled. `MasonryRoot::invalidate(path)` schedules one redraw
  for app state, and `CustomWidget::repaint` runs only while requested. Windows
  drive `MasonryRoot::needs_frame` and `complete_frame` like the window runner.
  Masonry holds one capture at a time, so releasing a second pointer ends the
  first; widgets track pointers by id.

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

`parse_skin_over`/`load_skin` retain the declaring origin through inheritance and
overlays. `Skin::resolve_with_font_policy` loads and admits each declared artwork
once; cloned skins share it. With `render` enabled, `compile` checks required
`Lottie.artwork` and present `active_artwork` names after parameter substitution,
returning `UiDocError::UnknownArtwork` with the declaring document and control
path. An absent optional active artwork remains absent, and direct optional
`Skin::artwork` lookup retains its `Option` contract. The resolved resource is
replayed by both hosts without source reads or JSON parsing during frames.

The Iced drawing adapter preserves linear interpolation, coincident stops and
premultiplied opacity with native vertex-colour meshes. Geometry is prepared
before caching, so unchanged controls reuse it without retessellation.

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ui).
