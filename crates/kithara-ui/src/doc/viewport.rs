use num_traits::cast::AsPrimitive;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::geom::{Pt, Rect, Transform};

/// A rejected document or host coordinate.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("invalid geometry field {field}")]
#[non_exhaustive]
pub struct GeometryError {
    pub field: &'static str,
}

impl GeometryError {
    pub(crate) const fn check(valid: bool, field: &'static str) -> Result<(), Self> {
        if valid { Ok(()) } else { Err(Self { field }) }
    }

    pub(crate) fn scale(scale: f64) -> Result<(), Self> {
        Self::check(scale.is_finite() && scale > 0.0, "device_scale")
    }
}

/// Logical distances from the surface edges.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Insets {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Insets {
    #[must_use]
    pub const fn new(top: f32, right: f32, bottom: f32, left: f32) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    pub(crate) fn reserved(self, keyboard: Self) -> Result<Self, GeometryError> {
        self.validate([
            "safe_area.top",
            "safe_area.right",
            "safe_area.bottom",
            "safe_area.left",
        ])?;
        keyboard.validate([
            "keyboard.top",
            "keyboard.right",
            "keyboard.bottom",
            "keyboard.left",
        ])?;
        Ok(Self::new(
            self.top.max(keyboard.top),
            self.right.max(keyboard.right),
            self.bottom.max(keyboard.bottom),
            self.left.max(keyboard.left),
        ))
    }

    fn validate(self, fields: [&'static str; 4]) -> Result<(), GeometryError> {
        let edges = [self.top, self.right, self.bottom, self.left];
        for (edge, field) in edges.into_iter().zip(fields) {
            GeometryError::check(edge.is_finite() && edge >= 0.0, field)?;
        }
        Ok(())
    }
}

/// How a design fits its parent.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub enum Fit {
    /// Center the design at the largest uniform scale that keeps it visible.
    #[default]
    Contain,
}

/// A document canvas in logical points.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Viewport {
    pub design_size: (f32, f32),
    #[serde(default)]
    pub fit: Fit,
    #[serde(default)]
    pub insets: Insets,
}

impl Viewport {
    #[must_use]
    pub const fn new(design_size: (f32, f32), fit: Fit, insets: Insets) -> Self {
        Self {
            design_size,
            fit,
            insets,
        }
    }

    pub(crate) fn fit_surface(
        self,
        physical: (u32, u32),
        device_scale: f64,
        reserved: Insets,
    ) -> Result<Option<FittedViewport>, GeometryError> {
        self.validate()?;
        GeometryError::scale(device_scale)?;
        let (width, height) = self.design_size;
        let left = reserved.left + self.insets.left;
        let top = reserved.top + self.insets.top;
        let w = AsPrimitive::<f32>::as_(f64::from(physical.0) / device_scale)
            - left
            - reserved.right
            - self.insets.right;
        let h = AsPrimitive::<f32>::as_(f64::from(physical.1) / device_scale)
            - top
            - reserved.bottom
            - self.insets.bottom;
        if w <= 0.0 || h <= 0.0 {
            return Ok(None);
        }
        let scale = match self.fit {
            Fit::Contain => (w / width).min(h / height),
        };
        let bounds = Rect {
            x: left + (w - scale * width) * 0.5,
            y: top + (h - scale * height) * 0.5,
            w: scale * width,
            h: scale * height,
        };
        GeometryError::check(
            scale.is_finite() && scale > 0.0 && bounds.x.is_finite() && bounds.y.is_finite(),
            "viewport.transform",
        )?;
        Ok(Some(FittedViewport { bounds, scale }))
    }

    /// Fits physical bounds. Returns no view when occlusion consumes either axis.
    ///
    /// # Errors
    /// Reports an invalid scale, dimension, inset or transform.
    pub fn resolve(
        self,
        physical: (u32, u32),
        device_scale: f64,
        safe_area: Insets,
        keyboard: Insets,
    ) -> Result<Option<FittedViewport>, GeometryError> {
        let reserved = safe_area.reserved(keyboard)?;
        self.fit_surface(physical, device_scale, reserved)
    }

    pub(crate) fn validate(self) -> Result<(), GeometryError> {
        let (w, h) = self.design_size;
        GeometryError::check(w.is_finite() && w > 0.0, "design_size.width")?;
        GeometryError::check(h.is_finite() && h > 0.0, "design_size.height")?;
        self.insets
            .validate(["insets.top", "insets.right", "insets.bottom", "insets.left"])
    }
}

/// The clip and uniform design-to-window map of one layout.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FittedViewport {
    bounds: Rect,
    scale: f32,
}

impl FittedViewport {
    #[must_use]
    pub const fn bounds(self) -> Rect {
        self.bounds
    }

    /// Converts a visible window point to design coordinates.
    #[must_use]
    pub fn local(self, window: Pt) -> Option<Pt> {
        self.bounds.contains(window).then(|| Pt {
            x: (window.x - self.bounds.x) / self.scale,
            y: (window.y - self.bounds.y) / self.scale,
        })
    }

    #[must_use]
    pub const fn transform(self) -> Transform {
        Transform {
            xx: self.scale,
            yy: self.scale,
            dx: self.bounds.x,
            dy: self.bounds.y,
            ..Transform::IDENTITY
        }
    }
}
