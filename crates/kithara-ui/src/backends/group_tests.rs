use iced::{
    Color, Length, Rectangle, Theme,
    mouse::Cursor,
    theme::Palette,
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
    let ink = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    for x in [4.0, 20.0] {
        list.fill_rect(
            Rect {
                x,
                y: 4.0,
                w: 36.0,
                h: 16.0,
            },
            ink,
        );
    }
    list.fill_rect(
        Rect {
            x: 4.,
            y: 50.,
            w: 40.,
            h: 8.,
        },
        Paint::Linear {
            from: Pt { x: 4., y: 50. },
            to: Pt { x: 44., y: 50. },
            stops: Stops::new(&[
                Stop {
                    offset: 0.,
                    color: Rgba { a: 0., ..ink },
                },
                Stop {
                    offset: 1.,
                    color: ink,
                },
            ])
            .expect("two gradient stops"),
        },
    );
    let skin = builtin::skin();
    let text = "MMMMMMMM";
    let run = TextContext::from(skin.text_resources.as_ref()).shape(text, skin.text.cell, None);
    list.text(
        &run,
        text,
        Transform::translate(Pt { x: 8.0, y: 36.0 }),
        ink,
    );
    list.finish()
}

fn check(pixels: &[u8], scale: usize) {
    let width = 64 * scale;
    let alpha = |x: usize, y: usize| pixels[4 * (y * width + x) + 3];
    let interior = [12, 28, 44].map(|x| alpha(x * scale, 10 * scale));
    eprintln!("scale={scale}, single/overlap/single={interior:?}");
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
    group.push_layer(
        Mix::Normal,
        0.5,
        Affine::IDENTITY,
        &Clip::new(0.0, 0.0, 48.0, 64.0),
    );
    group.append(&local, None);
    group.pop_layer();
    for scale in [1_u16, 2] {
        let mut scene = Scene::new();
        scene.append(&group, Some(Affine::scale(f64::from(scale))));
        let side = 64 * u32::from(scale);
        check(
            &raster
                .rasterise_at(&scene, (side, side), Clear::TRANSPARENT)
                .expect("pixels"),
            usize::from(scale),
        );
    }
}

#[kithara::test(timeout(Long))]
fn iced_isolates_overlaps_and_clips_glyphs() {
    let mut camera = Photographer::new().expect("camera");
    let theme = Theme::custom(
        "Clear",
        Palette {
            background: Color::TRANSPARENT,
            ..Theme::Dark.palette()
        },
    );
    for scale in [1_u16, 2] {
        let side = 64 * u32::from(scale);
        let widget = Shader::new(Picture)
            .width(Length::Fill)
            .height(Length::Fill);
        let pixels = camera
            .shoot(
                widget.into(),
                &theme,
                Geometry {
                    width: side,
                    height: side,
                    scale: scale.into(),
                },
            )
            .expect("pixels");
        check(&pixels, usize::from(scale));
    }
}

struct Picture;

impl Program<()> for Picture {
    type Primitive = Composite;
    type State = ();

    fn draw(&self, _: &(), _: Cursor, bounds: Rectangle) -> Composite {
        Composite::new(
            vec![crate::render::presentation::Part {
                bounds: bounds.into(),
                list: picture(),
                axes: Transform::IDENTITY,
            }]
            .into(),
            builtin::skin().text_resources.clone(),
            bounds,
            Rectangle {
                width: 48.,
                ..bounds
            },
            Transform::IDENTITY,
            0.5,
        )
    }
}
