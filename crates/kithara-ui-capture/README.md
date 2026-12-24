<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-ui-capture.svg)](https://crates.io/crates/kithara-ui-capture)
[![docs.rs](https://docs.rs/kithara-ui-capture/badge.svg)](https://docs.rs/kithara-ui-capture)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ui-capture

Photographs sets of UI pages into PNG files and compares two sets pixel by
pixel. A host implements `Stage` to open a page, advance its clock, and
rasterise it. The crate owns the film walk, file names, recorded geometry,
control cutouts, and budgeted comparisons. It knows no toolkit.

## Usage

```rust
use kithara_ui_capture::{Film, Geometry, Stage, shoot_set};

struct Blank {
    pixels: Vec<u8>,
}

impl Stage for Blank {
    type Page = &'static str;

    fn geometry(&self) -> Geometry {
        Geometry { height: 1, scale: 1.0, width: 1 }
    }

    fn shoot(&mut self) -> Result<&[u8], String> {
        Ok(&self.pixels)
    }

    fn tick(&mut self) {}

    fn turn(&mut self, _page: &Self::Page) -> Result<(), String> {
        Ok(())
    }
}

let dir = std::env::temp_dir().join("kithara-ui-capture-readme");
let mut stage = Blank { pixels: vec![0, 0, 0, 255] };
let written = shoot_set(&mut stage, &Film::stills(vec!["home"]), &dir).expect("capture succeeds");
assert_eq!(written, [dir.join("home.png")]);
let _ = std::fs::remove_dir_all(&dir);
```

## Integration

`kithara-ui` depends on this crate under its `capture` feature and adds
offscreen stages for both hosts. The gallery example and UI parity tests drive
both through it.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ui-capture) for detailed contracts, invariants, and internals.
