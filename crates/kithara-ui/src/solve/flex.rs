use num_traits::cast::AsPrimitive;

use super::{Alignment, Length, Limits, Padding, Point, Size, fluid};
use crate::layout::Axis;

pub(crate) struct Input<'a> {
    pub(crate) limits: &'a Limits,
    pub(crate) align_items: Alignment,
    pub(crate) axis: Axis,
    pub(crate) height: Length,
    pub(crate) width: Length,
    pub(crate) padding: Padding,
    pub(crate) items: Vec<Item>,
    pub(crate) spacing: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Item {
    pub(crate) offset: Point,
    pub(crate) declared: Size<Length>,
    pub(crate) size: Size,
    pub(super) main_minimum: Option<f32>,
    pub(super) main_maximum: Option<f32>,
    main_weight: Option<f32>,
}

impl Item {
    #[cfg(any(feature = "iced", feature = "masonry", test))]
    pub(crate) const fn new(
        declared: Size<Length>,
        main_minimum: Option<f32>,
        main_maximum: Option<f32>,
    ) -> Self {
        Self {
            offset: Point::ORIGIN,
            declared,
            size: Size::ZERO,
            main_minimum,
            main_maximum,
            main_weight: None,
        }
    }

    pub(super) fn main_weight(self, axis: Axis) -> f32 {
        let fill_factor = match axis {
            Axis::Horizontal => self.declared.width.fill_factor(),
            Axis::Vertical => self.declared.height.fill_factor(),
        };
        if fill_factor == 0 {
            0.0
        } else {
            self.main_weight.unwrap_or_else(|| f32::from(fill_factor))
        }
    }

    pub(crate) const fn weighted(declared: Size<Length>, main_weight: f32) -> Self {
        Self {
            offset: Point::ORIGIN,
            declared,
            size: Size::ZERO,
            main_minimum: None,
            main_maximum: None,
            main_weight: Some(main_weight),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Distribution {
    #[cfg(any(feature = "iced", feature = "masonry", test))]
    pub(crate) size: Size,
    pub(crate) items: Vec<Item>,
}

pub(crate) trait Measure {
    fn measure(&mut self, index: usize, limits: &Limits) -> Size;
}

pub(crate) fn resolve(input: Input<'_>, measure: &mut impl Measure) -> Distribution {
    let Input {
        axis,
        limits,
        width,
        height,
        padding,
        spacing,
        align_items,
        mut items,
    } = input;
    let limits = limits.width(width).height(height).shrink(padding);
    let gap_count: f32 = items.len().saturating_sub(1).as_();
    let total_spacing = spacing * gap_count;
    let max_cross = cross(axis, limits.max());
    let compression = limits.compression();
    let (_, cross_compress) = pack(axis, compression.width, compression.height);
    let mut pass = Pass {
        some_fill_cross: false,
        available: main(axis, limits.max()) - total_spacing,
        cross_extent: if cross_compress { 0.0 } else { max_cross },
    };
    pass.measure_non_fill(axis, &limits, &mut items, measure);
    pass.measure_cross_fill(axis, &limits, &mut items, measure);
    pass.distribute_fill(axis, &limits, &mut items, measure);
    let main_extent = pass.place(axis, padding, spacing, align_items, &mut items);

    #[cfg(any(feature = "iced", feature = "masonry", test))]
    let size = {
        let (intrinsic_width, intrinsic_height) = pack(axis, main_extent, pass.cross_extent);
        limits
            .resolve(width, height, Size::new(intrinsic_width, intrinsic_height))
            .expand(padding)
    };
    #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
    let _ = main_extent;

    Distribution {
        #[cfg(any(feature = "iced", feature = "masonry", test))]
        size,
        items,
    }
}

struct Pass {
    some_fill_cross: bool,
    available: f32,
    cross_extent: f32,
}

impl Pass {
    fn distribute_fill(
        &mut self,
        axis: Axis,
        limits: &Limits,
        items: &mut [Item],
        measure: &mut impl Measure,
    ) {
        let max_cross = cross(axis, limits.max());
        let compression = limits.compression();
        let (main_compress, cross_compress) = pack(axis, compression.width, compression.height);
        let (compress_x, compress_y) = pack(axis, main_compress, false);
        let child_compression = Size::new(compress_x, compress_y);
        let remaining = self.available.max(0.0);

        if !main_compress {
            let allocated_main = fluid::allocate(items, axis, remaining);
            for (index, (item, allocation)) in items.iter_mut().zip(allocated_main).enumerate() {
                let declared = item.declared;
                let fill_main_weight = item.main_weight(axis);
                let fill_cross_factor = cross_fill_factor(axis, declared);

                if fill_main_weight != 0.0 {
                    let max_main = if allocation.extent().is_nan() {
                        f32::INFINITY
                    } else {
                        allocation.extent()
                    };
                    let min_main = if max_main.is_infinite() {
                        0.0
                    } else {
                        max_main
                    };
                    let (min_width, min_height) = pack(axis, min_main, 0.0);
                    let (max_width, max_height) = pack(
                        axis,
                        max_main,
                        if fill_cross_factor == 0 {
                            max_cross
                        } else {
                            self.cross_extent
                        },
                    );
                    let child_limits = Limits::with_compression(
                        Size::new(min_width, min_height),
                        Size::new(max_width, max_height),
                        child_compression,
                    );
                    let size = measure.measure(index, &child_limits);

                    self.cross_extent = self.cross_extent.max(cross(axis, size));
                    item.size = size;
                }
            }
        }

        if cross_compress && self.some_fill_cross {
            for (index, item) in items.iter_mut().enumerate() {
                let declared = item.declared;
                let (main_size, cross_size) = pack(axis, declared.width, declared.height);

                if cross_size.fill_factor() == 0 {
                    continue;
                }

                let Length::Fixed(main_extent) = main_size else {
                    continue;
                };
                let (max_width, max_height) = pack(axis, main_extent, self.cross_extent);
                let child_limits = Limits::new(Size::ZERO, Size::new(max_width, max_height));
                let size = measure.measure(index, &child_limits);

                self.cross_extent = self.cross_extent.max(cross(axis, size));
                item.size = size;
            }
        }
    }

    fn measure_cross_fill(
        &mut self,
        axis: Axis,
        limits: &Limits,
        items: &mut [Item],
        measure: &mut impl Measure,
    ) {
        let compression = limits.compression();
        let (main_compress, cross_compress) = pack(axis, compression.width, compression.height);
        let (compress_x, compress_y) = pack(axis, main_compress, false);
        let child_compression = Size::new(compress_x, compress_y);
        if cross_compress && self.some_fill_cross {
            for (index, item) in items.iter_mut().enumerate() {
                let declared = item.declared;
                let (main_size, cross_size) = pack(axis, declared.width, declared.height);

                if (main_compress || item.main_weight(axis) == 0.0) && cross_size.fill_factor() != 0
                {
                    if let Length::Fixed(main_extent) = main_size {
                        self.available -= main_extent;
                        continue;
                    }

                    let (max_width, max_height) = pack(axis, self.available, self.cross_extent);
                    let child_limits = Limits::with_compression(
                        Size::ZERO,
                        Size::new(max_width, max_height),
                        child_compression,
                    );
                    let size = measure.measure(index, &child_limits);

                    self.available -= main(axis, size);
                    self.cross_extent = self.cross_extent.max(cross(axis, size));
                    item.size = size;
                }
            }
        }
    }

    fn measure_non_fill(
        &mut self,
        axis: Axis,
        limits: &Limits,
        items: &mut [Item],
        measure: &mut impl Measure,
    ) {
        let max_cross = cross(axis, limits.max());
        let compression = limits.compression();
        let (main_compress, cross_compress) = pack(axis, compression.width, compression.height);
        let (compress_x, compress_y) = pack(axis, main_compress, false);
        let child_compression = Size::new(compress_x, compress_y);
        for (index, item) in items.iter_mut().enumerate() {
            let declared = item.declared;
            let fill_main_weight = item.main_weight(axis);
            let fill_cross_factor = cross_fill_factor(axis, declared);

            if (main_compress || fill_main_weight == 0.0)
                && (!cross_compress || fill_cross_factor == 0)
            {
                let (max_width, max_height) = pack(
                    axis,
                    self.available,
                    if fill_cross_factor == 0 {
                        max_cross
                    } else {
                        self.cross_extent
                    },
                );
                let child_limits = Limits::with_compression(
                    Size::ZERO,
                    Size::new(max_width, max_height),
                    child_compression,
                );
                let size = measure.measure(index, &child_limits);

                self.available -= main(axis, size);
                self.cross_extent = self.cross_extent.max(cross(axis, size));
                item.size = size;
            } else {
                self.some_fill_cross = self.some_fill_cross || fill_cross_factor != 0;
            }
        }
    }

    fn place(
        &self,
        axis: Axis,
        padding: Padding,
        spacing: f32,
        align_items: Alignment,
        items: &mut [Item],
    ) -> f32 {
        let pad = pack(axis, padding.left, padding.top);
        let mut main_offset = pad.0;

        for (index, item) in items.iter_mut().enumerate() {
            if index > 0 {
                main_offset += spacing;
            }

            let (x, y) = pack(axis, main_offset, pad.1);
            item.offset = Point::new(x, y);
            align(item, axis, align_items, self.cross_extent);
            main_offset += main(axis, item.size);
        }

        main_offset - pad.0
    }
}

fn cross_fill_factor(axis: Axis, size: Size<Length>) -> u16 {
    match axis {
        Axis::Horizontal => size.height.fill_factor(),
        Axis::Vertical => size.width.fill_factor(),
    }
}

fn main(axis: Axis, size: Size) -> f32 {
    match axis {
        Axis::Horizontal => size.width,
        Axis::Vertical => size.height,
    }
}

fn cross(axis: Axis, size: Size) -> f32 {
    match axis {
        Axis::Horizontal => size.height,
        Axis::Vertical => size.width,
    }
}

fn pack<T>(axis: Axis, main: T, cross: T) -> (T, T) {
    match axis {
        Axis::Horizontal => (main, cross),
        Axis::Vertical => (cross, main),
    }
}

fn align(item: &mut Item, axis: Axis, alignment: Alignment, cross_extent: f32) {
    #[cfg(any(feature = "iced", feature = "masonry", test))]
    let free = cross_extent - cross(axis, item.size);
    #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
    let _ = cross_extent;
    let offset = match alignment {
        Alignment::Start => 0.0,
        #[cfg(any(feature = "iced", feature = "masonry", test))]
        Alignment::Center => free / 2.0,
        #[cfg(any(feature = "iced", feature = "masonry"))]
        Alignment::End => free,
    };

    match axis {
        Axis::Horizontal => item.offset.y += offset,
        Axis::Vertical => item.offset.x += offset,
    }
}
