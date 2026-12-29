#![forbid(unsafe_code)]

#[cfg(feature = "list")]
mod draw;
pub mod geom;
mod limits;

#[cfg(feature = "list")]
pub use draw::{
    Backend, CachedValue, Caps, DrawBuffers, DrawCmd, DrawList, DrawListBuilder, FillRule, Geom,
    Image, ImageId, LineCap, LineJoin, MAX_STOPS, Needs, Outline, Paint, Path, Pen, PoolPath,
    PoolStats, PoolText, Rgba, Stop, Stops, StopsError, SvgError, TRANSPARENT, Unsupported, Verb,
    ink, outline, replay, union,
};
pub use geom::{Pt, Rect, Transform};
pub use limits::{DrawPoolLimits, DrawPoolLimitsPatch};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
