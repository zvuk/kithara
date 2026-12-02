// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

mod common;
mod demuxer;
mod header;
mod tags;

pub use demuxer::MpaReader;
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
