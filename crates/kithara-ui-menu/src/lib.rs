#![forbid(unsafe_code)]

//! Platform-independent context-menu model: what a menu holds, never how it draws.

mod model;

pub use model::{Check, Command, IconId, Item, Menu, Radio, Shortcut, Submenu, Write};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
