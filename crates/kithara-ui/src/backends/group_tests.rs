use iced::{
    Color, Length, Rectangle, Theme,
    mouse::Cursor,
    widget::{Shader, shader::Program},
};
use kithara_test_utils::kithara;
use vello::{
    Scene,
    kurbo::{Affine, Rect as Clip},
    peniko::{Color as Clear, Mix},
};

use super::{VelloBackend, conformance::Rasteriser, iced_group::Composite};
use crate::{
    builtin,
    capture::{Geometry, Photographer},
    draw::{DrawList, DrawListBuilder, Paint, Pt, Rect, Rgba, Stop, Stops, Transform, replay},
    shaping::TextContext,
};

fn picture() -> DrawList {
    let mut list = DrawListBuilder::default();
    let ink = Rgba::from(Color::WHITE);
    let rect = |x, y, w, h| Rect { x, y, w, h };
    for x in [4., 20.] {
        list.fill_rect(rect(x, 4., 36., 16.), ink);
    }
    let stops = [0., 1.].map(|offset| Stop {
        offset,
        color: Rgba { a: offset, ..ink },
    });
    list.fill_rect(
        rect(4., 50., 40., 8.),
        Paint::Linear {
            from: Pt { x: 4., y: 50. },
            to: Pt { x: 44., y: 50. },
            stops: Stops::new(&stops).unwrap(),
        },
    );
    let skin = builtin::skin();
    let text = "MMMMMMMM";
    let run = TextContext::from(skin.text_resources.as_ref()).shape(text, skin.text.cell, None);
    let origin = Transform::translate(Pt { x: 8., y: 36. });
    list.text(&run, text, origin, ink);
    list.finish()
}
fn check(pixels: &[u8], scale: usize) {
    let width = 64 * scale;
    let alpha = |x: usize, y: usize| pixels[4 * (y * width + x) + 3];
    let interior = [12, 28, 44].map(|x| alpha(x * scale, 10 * scale));
    assert!(
        interior.iter().all(|a| matches!(a, 127 | 128)),
        "{interior:?}"
    );
    for (x, expected) in [(14, 32), (34, 96)] {
        assert!(alpha(x * scale, 54 * scale).abs_diff(expected) <= 3);
    }
    assert!((22 * scale..47 * scale).any(|y| (8 * scale..48 * scale).any(|x| alpha(x, y) > 60)));
    assert!((0..width).all(|y| (48 * scale..width).all(|x| alpha(x, y) == 0)));
}

#[kithara::test(timeout(Long))]
fn vello_isolates_overlaps_and_clips_glyphs() {
    let mut raster = Rasteriser::new().expect("Vello device");
    let mut local = Scene::new();
    replay(&picture(), &mut VelloBackend::new(&mut local));
    let mut group = Scene::new();
    let clip = Clip::new(0., 0., 48., 64.);
    group.push_layer(Mix::Normal, 0.5, Affine::IDENTITY, &clip);
    group.append(&local, None);
    group.pop_layer();
    for scale in [1_u16, 2] {
        let mut scene = Scene::new();
        scene.append(&group, Some(Affine::scale(f64::from(scale))));
        let side = 64 * u32::from(scale);
        let pixels = raster
            .rasterise_at(&scene, (side, side), Clear::TRANSPARENT)
            .unwrap();
        check(&pixels, scale.into());
    }
}

#[kithara::test(timeout(Long))]
fn iced_isolates_overlaps_and_clips_glyphs() {
    let mut camera = Photographer::new().expect("camera");
    let mut palette = Theme::Dark.palette();
    palette.background = Color::TRANSPARENT;
    let theme = Theme::custom("Clear", palette);
    for scale in [1_u16, 2] {
        let side = 64 * u32::from(scale);
        let widget = Shader::new(Picture)
            .width(Length::Fill)
            .height(Length::Fill);
        let size = Geometry {
            width: side,
            height: side,
            scale: scale.into(),
        };
        let pixels = camera.shoot(widget.into(), &theme, size).unwrap();
        check(&pixels, usize::from(scale));
    }
}

struct Picture;

impl Program<()> for Picture {
    type Primitive = Composite;
    type State = ();

    fn draw(&self, _: &(), _: Cursor, bounds: Rectangle) -> Composite {
        let mut part = crate::render::presentation::Part {
            slot: 0,
            masks: Vec::new(),
            bounds: bounds.into(),
            list: picture().into(),
            axes: Transform::IDENTITY,
        };
        part.bounds.x = -32.;
        let text = builtin::skin().text_resources.clone();
        let mut clip = bounds;
        clip.width = 48.;
        let pose = Transform::translate(Pt { x: 32., y: 0. });
        Composite::new(vec![part].into(), text, bounds, clip, pose, 0.5)
    }
}
