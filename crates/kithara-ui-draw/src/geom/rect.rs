use num_traits::ToPrimitive;

use super::Pt;

/// A toolkit-neutral rectangle in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "iced", derive(kithara_derive::Mirror))]
#[cfg_attr(feature = "iced", mirror(from = iced::Rectangle))]
pub struct Rect {
    #[cfg_attr(feature = "iced", mirror(rename = height))]
    pub h: f32,
    #[cfg_attr(feature = "iced", mirror(rename = width))]
    pub w: f32,
    pub x: f32,
    pub y: f32,
}

impl Rect {
    #[must_use]
    pub fn contains(self, point: Pt) -> bool {
        self.x <= point.x
            && point.x < self.x + self.w
            && self.y <= point.y
            && point.y < self.y + self.h
    }

    /// The overlapping region of two rectangles, or nothing when they only
    /// touch an edge, are disjoint, or either has a non-positive extent.
    #[must_use]
    pub fn intersect(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.w).min(other.x + other.w);
        let bottom = (self.y + self.h).min(other.y + other.h);
        (right > x && bottom > y).then_some(Self {
            h: bottom - y,
            w: right - x,
            x,
            y,
        })
    }

    #[must_use]
    pub fn uniform_horizontal_index(self, point: Pt, count: usize) -> Option<usize> {
        let last = count.checked_sub(1)?;
        let count = count.to_f32()?;
        let cell_width = (self.contains(point) && self.w > 0.0).then_some(self.w / count)?;
        ((point.x - self.x) / cell_width)
            .floor()
            .to_usize()
            .map(|index| index.min(last))
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::Rect;

    #[kithara::test]
    fn overlapping_rects_yield_their_intersection() {
        let left = Rect {
            h: 10.0,
            w: 10.0,
            x: 0.0,
            y: 0.0,
        };
        let right = Rect {
            h: 10.0,
            w: 10.0,
            x: 5.0,
            y: 5.0,
        };

        assert_eq!(
            left.intersect(right),
            Some(Rect {
                h: 5.0,
                w: 5.0,
                x: 5.0,
                y: 5.0,
            })
        );
    }

    #[kithara::test]
    fn touching_edges_are_empty() {
        let left = Rect {
            h: 4.0,
            w: 4.0,
            x: 0.0,
            y: 0.0,
        };
        let right = Rect {
            h: 4.0,
            w: 4.0,
            x: 4.0,
            y: 0.0,
        };

        assert_eq!(left.intersect(right), None);
    }

    #[kithara::test]
    fn disjoint_rects_are_empty() {
        let left = Rect {
            h: 2.0,
            w: 2.0,
            x: 0.0,
            y: 0.0,
        };
        let right = Rect {
            h: 2.0,
            w: 2.0,
            x: 5.0,
            y: 5.0,
        };

        assert_eq!(left.intersect(right), None);
    }

    #[kithara::test]
    fn empty_or_inverted_extents_are_empty() {
        let area = Rect {
            h: 8.0,
            w: 8.0,
            x: 0.0,
            y: 0.0,
        };
        let zero_width = Rect {
            h: 8.0,
            w: 0.0,
            x: 2.0,
            y: 2.0,
        };
        let zero_height = Rect {
            h: 0.0,
            w: 8.0,
            x: 2.0,
            y: 2.0,
        };
        let inverted = Rect {
            h: -4.0,
            w: -4.0,
            x: 4.0,
            y: 4.0,
        };

        assert_eq!(area.intersect(zero_width), None);
        assert_eq!(area.intersect(zero_height), None);
        assert_eq!(area.intersect(inverted), None);
    }
}
