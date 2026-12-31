use iced::{Color, Theme};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use vello::{Scene, kurbo::Affine, peniko::Color as Clear};

use super::{VelloBackend, conformance::Rasteriser};
use crate::{
    builtin,
    capture::{Geometry, Photographer},
    draw::{DrawList, DrawListBuilder, Paint, Pt, Rect, Rgba, Stop, Stops, Transform},
    render::{
        ArtBackend,
        presentation::{Endpoint, LayerKey, LayerState, Presentation},
    },
    shaping::TextContext,
};

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

fn picture() -> DrawList {
    let mut list = DrawListBuilder::default();
    let ink = Rgba::from(Color::WHITE);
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
            stops: Stops::new(&stops).expect("two ordered stops"),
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
fn both_renderers_isolate_overlaps_and_clip_glyphs() {
    let mut raster = Rasteriser::new().expect("Vello device");
    let mut camera = Photographer::new().expect("camera");
    let mut palette = Theme::Dark.palette();
    palette.background = Color::TRANSPARENT;
    let theme = Theme::custom("Clear", palette);
    let p = Presentation::new();
    let key = LayerKey::try_new("card").unwrap();
    let clip = rect(0., 0., 48., 64.);
    let mut state = LayerState::builder().opacity(0.5).clip(clip).build();
    state.pose.position.0 = 32.;
    let layer = Endpoint::new(key.clone(), state, false);
    p.submit("deck", vec![layer], None, Duration::ZERO).unwrap();
    let parts = [(key, vec![("x".into(), 1)])];
    p.reconcile(parts.into(), &[], ArtBackend::Iced, 1);
    let bounds = rect(-32., 0., 64., 64.);
    p.recording("x")
        .unwrap()
        .keep_transformed(bounds, &picture(), Transform::IDENTITY);
    let mut scene = Scene::new();
    VelloBackend::new(&mut scene).composite(&p, rect(0., 0., 64., 64.), Transform::IDENTITY);
    for scale in [1_u16, 2] {
        let side = 64 * u32::from(scale);
        let mut scaled = Scene::new();
        scaled.append(&scene, Some(Affine::scale(f64::from(scale))));
        let vello = raster
            .rasterise_at(&scaled, (side, side), Clear::TRANSPARENT)
            .unwrap();
        check(&vello, scale.into());
        let widget = crate::iced::layer::layer(&p, builtin::skin());
        let size = Geometry {
            width: side,
            height: side,
            scale: scale.into(),
        };
        let pixels = camera.shoot(widget, &theme, size).unwrap();
        assert!(!p.try_complete_frame().unwrap());
        check(&pixels, usize::from(scale));
    }
}
