<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-ui-menu.svg)](https://crates.io/crates/kithara-ui-menu)
[![docs.rs](https://docs.rs/kithara-ui-menu/badge.svg)](https://docs.rs/kithara-ui-menu)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ui-menu

Platform-independent menu data keeps item order and preserves scoped writes.

## Usage

```rust
use kithara_ui_menu::{Item, Menu};
let menu = Menu::from_iter([Item::Header("Deck".to_owned()), Item::Separator]);
assert_eq!(menu.len(), 2);
```
