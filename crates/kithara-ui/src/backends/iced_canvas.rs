use std::{cell::RefCell, ops::Range};

use iced::{
    Color, Font, Point, Radians, Rectangle, Size,
    advanced::{
        graphics::{Gradient, gradient::Linear},
        image::{FilterMethod, Handle, Image as IcedImage},
    },
    font::{Family, Stretch, Style, Weight},
    gradient::ColorStop,
    widget::canvas::{
        Fill, Frame, Path, Stroke as IcedStroke, fill,
        fill::Rule,
        path::{Arc, Builder},
        stroke::{LineCap as IcedCap, LineJoin as IcedJoin},
    },
};
use skrifa::{
    FontRef, GlyphId,
    instance::{LocationRef, NormalizedCoord, Size as FontSize},
    outline::{DrawSettings, OutlineGlyphCollection, OutlinePen},
};

use crate::{
    backends::uploads::Uploads,
    draw::{
        Backend, Caps, DrawCmd, DrawList, FillRule, Geom, Image, LineCap, LineJoin, Needs, Paint,
        Pen, Pt, Rect, Rgba, Transform, Verb,
    },
    shaping::{FontId, GlyphFace, GlyphRun, GlyphSegment, TextResources},
    skin::{FontFamily, FontWeight},
};

pub(crate) struct IcedBackend<'frame> {
    frame: &'frame mut Frame,
    resources: &'frame TextResources,
}

impl<'frame> IcedBackend<'frame> {
    pub(crate) const fn new(frame: &'frame mut Frame, resources: &'frame TextResources) -> Self {
        Self { frame, resources }
    }
}

/// Paints a whole list into a frame, keeping the order the list asked for.
///
/// This is the iced host's door, so it is where a list this backend cannot draw
/// is refused whole, exactly as [`replay`](crate::draw::replay) does for one
/// that walks the list itself.
///
/// `iced_wgpu` pastes a clipped sub-frame's geometry *ahead* of whatever its
/// parent drew directly, so a control that fills its own box and then draws
/// inside a clip would paint over its own clipped content. Nothing is drawn
/// directly here: every run of commands goes through a sub-frame too, and the
/// pastes then land in list order.
pub(crate) fn replay_ordered(list: &DrawList, frame: &mut Frame, resources: &TextResources) {
    let whole = Rect {
        h: frame.height(),
        w: frame.width(),
        x: 0.0,
        y: 0.0,
    };
    replay_ordered_in(list, frame, resources, whole);
}

/// The same, for a frame whose clip does not start at the frame's own origin.
///
/// A sub-frame is opened on a region rather than a size, so this backend has to
/// be told the one its caller opened: read back off the frame it would say
/// `0, 0`, and a posed control — one whose drawing the pose carried above or
/// left of its box — would lose exactly the part that left.
fn replay_ordered_in(list: &DrawList, frame: &mut Frame, resources: &TextResources, region: Rect) {
    if let Err(error) = <IcedBackend<'_> as Backend>::CAPS.accepts(Needs::from(list)) {
        tracing::error!(%error, "the iced backend refused a draw list it cannot draw");
        return;
    }
    ordered(list.commands(), frame, resources, region);
}

/// Splits `list` into contiguous command slices so an image never shares an
/// iced layer with non-image commands that follow it.
///
/// Inside one iced layer, `iced_wgpu` draws every mesh before every image;
/// starting a fresh layer when non-image geometry follows an image keeps the
/// draw order identical to the neutral list and to Vello.
pub(crate) fn layer_ranges(list: &DrawList) -> Vec<Range<usize>> {
    if let Err(error) = <IcedBackend<'_> as Backend>::CAPS.accepts(Needs::from(list)) {
        tracing::error!(%error, "the iced backend refused a draw list it cannot draw");
        return Vec::new();
    }
    let commands = list.commands();
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    let mut saw_image = false;
    for (index, command) in commands.iter().enumerate() {
        let has_image = command_has_image(command);
        let has_mesh = command_has_mesh(command);
        if saw_image && has_mesh && index > start {
            ranges.push(start..index);
            start = index;
            saw_image = false;
        }
        saw_image |= has_image;
    }
    if start < commands.len() {
        ranges.push(start..commands.len());
    }
    ranges
}

/// Replays one slice of a validated [`DrawList`] into `frame` in order.
pub(crate) fn replay_slice_ordered_in(
    commands: &[DrawCmd],
    frame: &mut Frame,
    resources: &TextResources,
    region: Rect,
) {
    ordered(commands, frame, resources, region);
}

fn command_has_image(command: &DrawCmd) -> bool {
    match command {
        DrawCmd::Image { .. } => true,
        DrawCmd::Clip { list, .. } => list.commands().iter().any(command_has_image),
        DrawCmd::Fill { .. } | DrawCmd::Stroke { .. } | DrawCmd::Text { .. } => false,
    }
}

fn command_has_mesh(command: &DrawCmd) -> bool {
    match command {
        DrawCmd::Fill { .. } | DrawCmd::Stroke { .. } | DrawCmd::Text { .. } => true,
        DrawCmd::Clip { list, .. } => list.commands().iter().any(command_has_mesh),
        DrawCmd::Image { .. } => false,
    }
}

fn ordered(commands: &[DrawCmd], frame: &mut Frame, resources: &TextResources, bounds: Rect) {
    let mut run: Vec<&DrawCmd> = Vec::new();
    for command in commands {
        if let DrawCmd::Clip { region, list } = command {
            flush(&mut run, frame, resources, bounds);
            if let Some(clipped) = intersect(bounds, *region) {
                frame.with_clip(region_of(clipped), |frame| {
                    ordered(list.commands(), frame, resources, clipped);
                });
            }
        } else {
            run.push(command);
        }
    }
    flush(&mut run, frame, resources, bounds);
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    (right > left && bottom > top).then_some(Rect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    })
}

fn flush(run: &mut Vec<&DrawCmd>, frame: &mut Frame, resources: &TextResources, bounds: Rect) {
    if run.is_empty() {
        return;
    }
    let commands = std::mem::take(run);
    frame.with_clip(region_of(bounds), |frame| {
        let mut backend = IcedBackend::new(frame, resources);
        for command in commands {
            match command {
                DrawCmd::Clip { region, list } => backend.clip(*region, list),
                DrawCmd::Fill { geom, paint } => backend.fill(geom, *paint),
                DrawCmd::Image { image, rect, turn } => backend.image(image, *rect, *turn),
                DrawCmd::Stroke { geom, color, pen } => backend.stroke(geom, *color, *pen),
                DrawCmd::Text {
                    run,
                    content,
                    transform,
                    color,
                } => backend.text(run, content, *transform, *color),
            }
        }
    });
}

/// Keeps the native image identity across redraws and independent wave widgets.
fn handle(image: &Image) -> Option<Handle> {
    thread_local! {
        static UPLOADED: RefCell<Uploads<Handle>> = RefCell::default();
    }
    UPLOADED.with_borrow_mut(|uploaded| {
        uploaded.get(image, |rgba| {
            Handle::from_rgba(image.width(), image.height(), rgba.to_vec())
        })
    })
}

const fn region_of(region: Rect) -> Rectangle {
    Rectangle {
        height: region.h,
        width: region.w,
        x: region.x,
        y: region.y,
    }
}

impl Backend for IcedBackend<'_> {
    /// iced 0.14 has one kind of gradient, and it is linear: `iced_core`'s own
    /// `Gradient` documents the radial one as still to be decided. There is
    /// nothing below it to reach for either, so a list that asks for a radial
    /// ramp is refused rather than approximated with a flat colour.
    const CAPS: Caps = Caps {
        radial_gradient: false,
        ..Caps::EVERYTHING
    };

    fn clip(&mut self, region: Rect, list: &DrawList) {
        ordered(list.commands(), self.frame, self.resources, region);
    }

    fn fill(&mut self, geom: &Geom, paint: Paint) {
        if let (Geom::Rect(rect), Paint::Solid(color)) = (geom, paint) {
            self.frame.fill_rectangle(
                Point::new(rect.x, rect.y),
                Size::new(rect.w, rect.h),
                Color::from(color),
            );
        } else if let Some(style) = style(paint) {
            self.frame.fill(
                &path(geom),
                Fill {
                    style,
                    rule: rule(geom),
                },
            );
        } else {
            tracing::error!("a paint iced cannot spell reached it past the door");
        }
    }

    fn image(&mut self, image: &Image, rect: Rect, turn: f32) {
        let Some(handle) = handle(image) else {
            tracing::error!(
                id = image.id().as_str(),
                "a picture rendered on the device reached the iced canvas, which holds no \
                 binding for it"
            );
            return;
        };
        self.frame.draw_image(
            region_of(rect),
            IcedImage::new(handle)
                .filter_method(FilterMethod::Linear)
                .snap(false)
                .rotation(Radians(turn)),
        );
    }

    fn stroke(&mut self, geom: &Geom, color: Rgba, pen: Pen) {
        self.frame.stroke(&path(geom), stroke(color, pen));
    }

    fn text(&mut self, run: &GlyphRun, _content: &str, transform: Transform, color: Rgba) {
        let resources = self.resources;
        let path = Path::new(|builder| {
            for segment in run.segments() {
                match segment.face() {
                    GlyphFace::Embedded(font) => draw_segment(
                        builder,
                        segment,
                        resources.outlines(*font),
                        run.size(),
                        transform,
                    ),
                    GlyphFace::System(data) => {
                        let font = match FontRef::from_index(data.data.as_ref(), data.index) {
                            Ok(font) => font,
                            Err(error) => {
                                tracing::warn!(
                                    blob = data.data.id(),
                                    index = data.index,
                                    ?error,
                                    "failed to parse system font face"
                                );
                                continue;
                            }
                        };
                        let outlines = OutlineGlyphCollection::new(&font);
                        draw_segment(builder, segment, &outlines, run.size(), transform);
                    }
                }
            }
        });
        self.frame.fill(&path, Color::from(color));
    }
}

fn draw_segment(
    builder: &mut Builder,
    segment: &GlyphSegment,
    outlines: &OutlineGlyphCollection<'_>,
    size: f32,
    transform: Transform,
) {
    let normalized_coords = segment
        .normalized_coords()
        .iter()
        .map(|coord| NormalizedCoord::from_bits(*coord))
        .collect::<Vec<NormalizedCoord>>();
    let location = LocationRef::new(&normalized_coords);
    for glyph in segment.glyphs() {
        let Some(outline) = outlines.get(GlyphId::new(glyph.id)) else {
            continue;
        };
        let mut pen = IcedOutline {
            builder,
            transform,
            glyph: Pt {
                x: glyph.x,
                y: glyph.y,
            },
        };
        let settings = DrawSettings::unhinted(FontSize::new(size), location);
        if let Err(error) = outline.draw(settings, &mut pen) {
            tracing::warn!(
                face = ?segment.face(),
                glyph_id = glyph.id,
                ?error,
                "failed to draw glyph outline"
            );
        }
    }
}

pub(crate) const fn font(family: FontFamily, weight: FontWeight) -> Font {
    let face = FontId::select(family, weight);
    let weight = match weight {
        FontWeight::Normal => Weight::Normal,
        FontWeight::Medium => Weight::Medium,
        FontWeight::Semibold => Weight::Semibold,
        FontWeight::Bold => Weight::Bold,
    };
    Font {
        weight,
        family: Family::Name(face.family_name()),
        stretch: Stretch::Normal,
        style: Style::Normal,
    }
}

/// One paint as iced spells it, or nothing when iced has no way to spell it. A
/// ramp's ends are already in the same pixels as the shape, which is the space
/// an iced linear gradient reads them in.
fn style(paint: Paint) -> Option<fill::Style> {
    match paint {
        Paint::Linear { from, stops, to } => {
            let mut gradient = Linear::new(from.into(), to.into());
            for (slot, stop) in gradient.stops.iter_mut().zip(stops.as_slice()) {
                *slot = Some(ColorStop {
                    offset: stop.offset,
                    color: Color::from(stop.color),
                });
            }
            Some(fill::Style::Gradient(Gradient::Linear(gradient)))
        }
        Paint::Radial { .. } => None,
        Paint::Solid(color) => Some(fill::Style::Solid(Color::from(color))),
    }
}

/// How a shape decides its own interior. Only an authored outline can ask for
/// anything but the default.
fn rule(geom: &Geom) -> Rule {
    match geom {
        Geom::Path(path) => match path.rule() {
            FillRule::EvenOdd => Rule::EvenOdd,
            FillRule::NonZero => Rule::NonZero,
        },
        Geom::Arc { .. }
        | Geom::Circle { .. }
        | Geom::Line { .. }
        | Geom::Rect(_)
        | Geom::RoundedRect { .. } => Rule::NonZero,
    }
}

pub(crate) fn path(geom: &Geom) -> Path {
    match geom {
        Geom::Arc {
            center,
            radius,
            start,
            end,
        } => Path::new(|builder| {
            builder.arc(Arc {
                radius: *radius,
                center: (*center).into(),
                start_angle: Radians(*start),
                end_angle: Radians(*end),
            });
        }),
        Geom::Circle { center, radius } => Path::circle((*center).into(), *radius),
        Geom::Line { from, to } => Path::line((*from).into(), (*to).into()),
        Geom::Path(outline) => Path::new(|builder| {
            for verb in outline.verbs() {
                match *verb {
                    Verb::Close => builder.close(),
                    Verb::CurveTo { first, second, to } => {
                        builder.bezier_curve_to(first.into(), second.into(), to.into());
                    }
                    Verb::LineTo(to) => builder.line_to(to.into()),
                    Verb::MoveTo(to) => builder.move_to(to.into()),
                    Verb::QuadTo { control, to } => {
                        builder.quadratic_curve_to(control.into(), to.into());
                    }
                }
            }
        }),
        Geom::Rect(rect) => Path::rectangle(Point::new(rect.x, rect.y), Size::new(rect.w, rect.h)),
        Geom::RoundedRect { rect, radius } => Path::rounded_rectangle(
            Point::new(rect.x, rect.y),
            Size::new(rect.w, rect.h),
            (*radius).into(),
        ),
    }
}

struct IcedOutline<'builder> {
    builder: &'builder mut Builder,
    glyph: Pt,
    transform: Transform,
}

impl IcedOutline<'_> {
    fn point(&self, x: f32, y: f32) -> Point {
        self.transform
            .apply(Pt {
                x: self.glyph.x + x,
                y: self.glyph.y - y,
            })
            .into()
    }
}

impl OutlinePen for IcedOutline<'_> {
    fn close(&mut self) {
        self.builder.close();
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.builder
            .bezier_curve_to(self.point(cx0, cy0), self.point(cx1, cy1), self.point(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(self.point(x, y));
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(self.point(x, y));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.builder
            .quadratic_curve_to(self.point(cx0, cy0), self.point(x, y));
    }
}

fn stroke(color: Rgba, pen: Pen) -> IcedStroke<'static> {
    IcedStroke::default()
        .with_color(Color::from(color))
        .with_width(pen.width)
        .with_line_cap(match pen.cap {
            LineCap::Butt => IcedCap::Butt,
            LineCap::Round => IcedCap::Round,
            LineCap::Square => IcedCap::Square,
        })
        .with_line_join(match pen.join {
            LineJoin::Bevel => IcedJoin::Bevel,
            LineJoin::Miter => IcedJoin::Miter,
            LineJoin::Round => IcedJoin::Round,
        })
}

#[cfg(test)]
mod scroll_tests {
    use std::collections::BTreeMap;

    use iced::{
        Event, Pixels, Rectangle, Size,
        advanced::{
            Shell, Widget as _, clipboard,
            layout::{Layout, Node},
            widget::Tree,
        },
        mouse::Cursor,
        window,
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use kithara_test_utils::kithara;

    use super::handle;
    use crate::{
        atoms::{
            button::VisualState,
            wave::{
                face::{
                    Drawn, Wave,
                    tests::{art, hero},
                },
                snapshot::WaveformData,
            },
        },
        builtin,
        draw::{DrawBuffers, DrawCmd, DrawList, Rect},
        iced::{controls::Paint, fonts::SANS},
        module::WaveStyle,
        render::{WaveBands, WaveBucket, WaveformView},
    };

    fn collect_strip_images(list: &DrawList, found: &mut BTreeMap<String, crate::draw::Image>) {
        for command in list.commands() {
            match command {
                DrawCmd::Image { image, .. } if image.id().as_str().starts_with("wave-strip:") => {
                    found.insert(image.id().as_str().to_owned(), image.clone());
                }
                DrawCmd::Clip { list, .. } => collect_strip_images(list, found),
                _ => {}
            }
        }
    }

    fn handles(list: &DrawList, found: &mut BTreeMap<String, iced::advanced::image::Id>) {
        let mut images = BTreeMap::new();
        collect_strip_images(list, &mut images);
        for (id, image) in images {
            found.insert(id, handle(&image).expect("raster image").id());
        }
    }

    #[kithara::test]
    fn live_wave_widgets_with_equal_image_ids_retain_both_handles() {
        let first = art("shared-wave-strip", 8, 8);
        let second = art("shared-wave-strip", 8, 8);
        let first_handle = handle(&first).unwrap();
        let second_handle = handle(&second).unwrap();
        for _ in 0..4 {
            assert_eq!(handle(&first).unwrap().id(), first_handle.id());
            assert_eq!(handle(&second).unwrap().id(), second_handle.id());
        }
    }

    #[kithara::test]
    #[case::retina_2x(2.0)]
    #[case::retina_3x(3.0)]
    fn painted_wave_reuses_gpu_handles_across_progress_updates(#[case] scale: f32) {
        let skin = builtin::skin();
        let (_, mut data) = hero(skin);
        let pools = DrawBuffers::default();
        let bounds = Rect {
            x: 23.0,
            y: 17.0,
            w: 640.0,
            h: 320.0,
        };
        let renderer =
            FallbackRenderer::Secondary(iced_tiny_skia::Renderer::new(SANS, Pixels(14.0)));
        let element =
            Paint::pooled(Wave::new(WaveStyle::Hero, skin), data.clone(), skin, &pools).view();
        let mut tree = Tree::new(element.as_widget());
        let node = Node::new(Size::new(bounds.w, bounds.h));
        let mut previous = BTreeMap::new();
        for frame in 0_u16..4 {
            data.progress = 0.3 + f32::from(frame) * 0.00001;
            let mut paint =
                Paint::pooled(Wave::new(WaveStyle::Hero, skin), data.clone(), skin, &pools);
            if frame == 0 {
                paint.update(
                    &mut tree,
                    &Event::Window(window::Event::Rescaled(scale)),
                    Layout::new(&node),
                    Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut Vec::new()),
                    &Rectangle::with_size(Size::new(bounds.w, bounds.h)),
                );
            }
            let list = paint.draw_list(tree.state.downcast_ref(), bounds, VisualState::Idle);
            let mut current = BTreeMap::new();
            handles(&list, &mut current);
            assert!(!current.is_empty(), "hero must emit strip images");
            if frame > 0 {
                let mut reused = 0;
                for (id, handle) in &current {
                    if let Some(old) = previous.get(id) {
                        assert_eq!(handle, old, "frame {frame} reallocated {id}");
                        reused += 1;
                    }
                }
                assert!(reused > 0, "scroll must retain overlapping strips");
            }
            previous = current;
        }
    }

    #[kithara::test]
    fn painted_wave_replaces_strips_when_buckets_switch_at_same_revision() {
        let skin = builtin::skin();
        let (_, mut data_a) = hero(skin);
        let mut data_b = data_a.clone();
        let left_only = vec![
            WaveBucket {
                left: [255; 4],
                right: [0; 4],
            };
            64
        ];
        let right_only = vec![
            WaveBucket {
                left: [0; 4],
                right: [255; 4],
            };
            64
        ];
        fn view_with(buckets: &[WaveBucket]) -> WaveformView<'_> {
            WaveformView {
                buckets,
                bands: WaveBands::Three,
                unready: &[],
                beats: &[],
                cues: &[],
                downbeats: &[],
                bpm: Some(128.0),
                r#loop: None,
                revision: 1,
            }
        }
        data_a.waveform = Some(WaveformData::from(view_with(&left_only)));
        data_b.waveform = Some(WaveformData::from(view_with(&right_only)));
        data_a.progress = 0.3;
        data_b.progress = 0.3;

        let pools = DrawBuffers::default();
        let bounds = Rect {
            x: 23.0,
            y: 17.0,
            w: 640.0,
            h: 320.0,
        };
        let renderer =
            FallbackRenderer::Secondary(iced_tiny_skia::Renderer::new(SANS, Pixels(14.0)));
        let element = Paint::pooled(
            Wave::new(WaveStyle::Hero, skin),
            data_a.clone(),
            skin,
            &pools,
        )
        .view();
        let mut tree = Tree::new(element.as_widget());
        let node = Node::new(Size::new(bounds.w, bounds.h));

        let mut draw_frame = |frame: usize, data: &Drawn| {
            let mut paint =
                Paint::pooled(Wave::new(WaveStyle::Hero, skin), data.clone(), skin, &pools);
            if frame == 0 {
                paint.update(
                    &mut tree,
                    &Event::Window(window::Event::Rescaled(2.0)),
                    Layout::new(&node),
                    Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut Vec::new()),
                    &Rectangle::with_size(Size::new(bounds.w, bounds.h)),
                );
            }
            paint.draw_list(tree.state.downcast_ref(), bounds, VisualState::Idle)
        };

        let list_a = draw_frame(0, &data_a);
        let mut images_a = BTreeMap::new();
        collect_strip_images(&list_a, &mut images_a);
        assert!(!images_a.is_empty());

        let list_b = draw_frame(1, &data_b);
        let mut images_b = BTreeMap::new();
        collect_strip_images(&list_b, &mut images_b);
        assert!(!images_b.is_empty());
        let pixels_a: Vec<&[u8]> = images_a
            .values()
            .filter_map(|img| img.rgba().map(AsRef::as_ref))
            .collect();
        let pixels_b: Vec<&[u8]> = images_b
            .values()
            .filter_map(|img| img.rgba().map(AsRef::as_ref))
            .collect();
        assert!(
            pixels_a != pixels_b,
            "switching waveform buckets at equal revision must re-rasterize strips"
        );

        let mut handles_b = BTreeMap::new();
        handles(&list_b, &mut handles_b);
        data_b.progress = 0.30001;
        let list_b_scrolled = draw_frame(2, &data_b);
        let mut handles_scrolled = BTreeMap::new();
        handles(&list_b_scrolled, &mut handles_scrolled);
        assert!(!handles_scrolled.is_empty());
        let reused = handles_scrolled
            .iter()
            .filter(|(id, h)| handles_b.get(*id) == Some(*h))
            .count();
        assert!(
            reused > 0,
            "scrolling after source switch must reuse handles"
        );
    }
}
