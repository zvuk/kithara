use std::{cell::RefCell, ops::Range};

use iced::{
    Color, Font, Point, Radians, Rectangle, Size,
    advanced::{
        graphics::{Gradient, geometry::frame::Backend as FrameBackend, gradient::Linear},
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
use iced_wgpu::geometry::Frame as RawFrame;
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

struct IcedBackend<'frame, F = Frame> {
    frame: &'frame mut F,
    resources: &'frame TextResources,
}

impl<'frame, F> IcedBackend<'frame, F> {
    pub(crate) const fn new(frame: &'frame mut F, resources: &'frame TextResources) -> Self {
        Self { frame, resources }
    }
}

/// Paints a whole list into a frame, keeping the order the list asked for.
///
/// This is the iced host entry point. Unsupported lists are refused whole,
/// matching [`replay`](crate::draw::replay).
///
/// `iced_wgpu` pastes clipped sub-frames *ahead* of direct parent drawing, so
/// parent fills would cover clipped content. Every command run uses a sub-frame
/// here so pastes stay in list order.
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
/// Sub-frames open on regions, not sizes, so callers must pass the region.
/// Reading back from the frame returns `0, 0`, clipping posed content placed
/// above or left of its box.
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
/// Inside one iced layer, `iced_wgpu` draws all meshes before all images.
/// Starting a new layer after an image preserves draw order matching Vello and
/// the neutral list.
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
        let has_image = command_has(command, CommandContent::Image);
        let has_mesh = command_has(command, CommandContent::Mesh);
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

pub(crate) fn replay_slice_ordered_in(
    commands: &[DrawCmd],
    frame: &mut Frame,
    resources: &TextResources,
    region: Rect,
) {
    ordered(commands, frame, resources, region);
}

#[derive(Clone, Copy)]
enum CommandContent {
    Image,
    Mesh,
}

fn command_has(command: &DrawCmd, content: CommandContent) -> bool {
    match (command, content) {
        (DrawCmd::Image { .. }, CommandContent::Image)
        | (
            DrawCmd::Fill { .. } | DrawCmd::Stroke { .. } | DrawCmd::Text { .. },
            CommandContent::Mesh,
        ) => true,
        (DrawCmd::Clip { list, .. }, content) => list
            .commands()
            .iter()
            .any(|command| command_has(command, content)),
        _ => false,
    }
}

pub(super) fn ordered(
    commands: &[DrawCmd],
    frame: &mut impl Canvas,
    resources: &TextResources,
    bounds: Rect,
) {
    let mut run: Vec<&DrawCmd> = Vec::new();
    for command in commands {
        if let DrawCmd::Clip { region, list } = command {
            flush(&mut run, frame, resources, bounds);
            if let Some(clipped) = bounds.intersect(*region) {
                frame.with_clip(rect_rectangle(clipped), |frame| {
                    ordered(list.commands(), frame, resources, clipped);
                });
            }
        } else {
            run.push(command);
        }
    }
    flush(&mut run, frame, resources, bounds);
}

fn flush(
    run: &mut Vec<&DrawCmd>,
    frame: &mut impl Canvas,
    resources: &TextResources,
    bounds: Rect,
) {
    if run.is_empty() {
        return;
    }
    let commands = std::mem::take(run);
    frame.with_clip(rect_rectangle(bounds), |frame| {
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

pub(crate) const fn rect_rectangle(region: Rect) -> Rectangle {
    Rectangle {
        height: region.h,
        width: region.w,
        x: region.x,
        y: region.y,
    }
}

impl<F: Canvas> Backend for IcedBackend<'_, F> {
    /// iced 0.14 only supports linear gradients; `iced_core` leaves radial
    /// undecided. No lower layer offers them, so radial ramps are refused
    /// instead of approximated flat.
    const CAPS: Caps = crate::render::ArtBackend::Iced.caps();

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
            rect_rectangle(rect),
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

pub(super) trait Canvas: Sized {
    fn draw_image(&mut self, rect: Rectangle, image: IcedImage);
    fn fill(&mut self, path: &Path, fill: impl Into<Fill>);
    fn fill_rectangle(&mut self, point: Point, size: Size, color: Color);
    fn stroke(&mut self, path: &Path, stroke: IcedStroke<'static>);
    fn with_clip(&mut self, bounds: Rectangle, paint: impl FnOnce(&mut Self));
}

impl Canvas for Frame {
    delegate::delegate! {
        to self {
            fn draw_image(&mut self, rect: Rectangle, image: IcedImage);
            fn fill(&mut self, path: &Path, fill: impl Into<Fill>);
            fn fill_rectangle(&mut self, point: Point, size: Size, color: Color);
            fn stroke(&mut self, path: &Path, stroke: IcedStroke<'static>);
            fn with_clip(&mut self, bounds: Rectangle, paint: impl FnOnce(&mut Self));
        }
    }
}

impl Canvas for RawFrame {
    fn draw_image(&mut self, rect: Rectangle, image: IcedImage) {
        FrameBackend::draw_image(self, rect, image);
    }

    fn fill(&mut self, path: &Path, fill: impl Into<Fill>) {
        FrameBackend::fill(self, path, fill);
    }

    fn fill_rectangle(&mut self, point: Point, size: Size, color: Color) {
        FrameBackend::fill_rectangle(self, point, size, color);
    }

    fn stroke(&mut self, path: &Path, stroke: IcedStroke<'static>) {
        FrameBackend::stroke(self, path, stroke);
    }

    fn with_clip(&mut self, bounds: Rectangle, paint: impl FnOnce(&mut Self)) {
        let mut child = self.draft(bounds);
        paint(&mut child);
        self.paste(child);
    }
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
