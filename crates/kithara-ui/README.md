<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-ui.svg)](https://crates.io/crates/kithara-ui)
[![docs.rs](https://docs.rs/kithara-ui/badge.svg)](https://docs.rs/kithara-ui)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ui

RON layouts compile to `CompiledUi`.

- Key `ModuleDoc.interactions` by module-relative path. `Curved` adds a fader mask,
  vertical or angular motion and an optional detent.
- `Press` sends timed `UiEvent::Press` events. Only single and double activations
  write commands. Set the double binding and window together. Use
  `Ui::next_press_deadline` and `frame_with_input`.
- An `Object` in a `Stage` can set `layer: Some("card")`, `layer_clip` and
  `layer_opacity`. Visible keys must be unique per stage. Tracks paint in
  list order. Clips use parent coordinates. Groups apply opacity once.
- Keep visible keys adjacent. Use the full stage path as scope. Increase
  the revision per request. Tracks block input by default. For inverse hit
  testing, use `InputPolicy::Destination`. Check `Ui::take_transition_error`.
- Use `render::tree::try_present` or `App::transition`. With no rule or zero
  duration, the target appears at once. Advance time. End each frame with
  `Presentation::try_complete_frame` or `Ui::complete_frame`.
  Arm the earliest deadline. Wait for events when idle.
- Set `fonts: {Sans: ["sans.ttf"]}` relative to the skin. Each skin uses its
  fonts for layout and paint. A variable font can supply all weights.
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
- Iced and Masonry share `render::document` and layout. Masonry adds retained
  widgets, typed actions, pointer capture and native layers.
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

Map caller-owned Lottie JSON.

```ron
(schema: "kithara.skin", version: 1, id: "caller",
 artworks: {"caller": "art/picture.json"})
```

Overlays keep asset origins. Pass `skin.document()` to `compile` to reuse
decoded sheets and animations. `Skin::artwork` returns an `Option`.
With `render`, unknown Lottie names give `UiDocError::UnknownArtwork`.

`Skin::resolve_for_layout` reports the control path, state and backend for
invalid control images. `Skin::resolve` checks all declarations without a layout.

Set `UiConfig.art_backend` before compilation. Use WGPU for keyed layers.
Without a presentation, `try_render` rejects them with
`AdmissionError::Image(Unsupported::Group)`. If the plan or device rejects
a group, the error is `AdmissionError::Plan(TransitionError::Unsupported)`.

Use a label and `art: (normal: Icon(Play), active: Icon(Pause))`.
Priority is disabled, pressed, active, normal. `Segmented` writes keys
for images and indices for strings.

Iced caches meshes for linear interpolation, coincident stops and
premultiplied opacity.

Use `region::Editor::bind` to switch sources and `replace` for updates.

Linked width error is <= 2 * ulp(original width).
At step 0.1, [0.0, 0.1] can move to [0.2, 0.3].
An exact shift can snap one ULP to a bound at the same tick count.

Forward slot input and share the editor frame with `region::Wave`.
Nested lists use `list.child()` to reuse a supplied draw pool.
Custom hosts can start with an unpooled list.

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ui).

Register `render::custom::TwoAxis` with `CustomKinds::with`. Map `PairAction`
to host events for a rectangle or semicircle. Drag to preview, release to
commit. Escape or capture loss cancels. Space switches axes. Arrows step.
