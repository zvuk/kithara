#[path = "../../../kithara-ui/tests/embedded/pair_host.rs"]
mod pair_host;

use kithara_test_utils::kithara;
use kithara_ui::{
    app::Ui,
    interact::{Input, Key, Modifiers, PointerPhase},
    render::{UiEvent, WriteValue},
};
use kithara_ui_gallery::custom;
use vello::{
    Scene,
    kurbo::{Affine, Rect, RoundedRect},
    peniko::{Color, Fill},
};

use self::pair_host::{MODULE, Panel, frame, mount, send, switch, write};

#[kithara::test]
fn gallery_matches_external_pair_bounds_and_actions() {
    mount(&custom::kinds(), MODULE, |ui| {
        let bounds = |ui: &Ui<'_, Panel>| {
            ["demo/pair", "demo/rect"].map(|path| ui.rect_of(path).expect("pair"))
        };
        let original = bounds(ui);
        for light in [false, true] {
            if light {
                switch(ui);
            }
            let [arc, rect] = bounds(ui);
            assert_eq!([arc, rect], original);
            assert_eq!((arc.w, arc.h, rect.w, rect.h), (140.0, 100.0, 140.0, 100.0));
            assert!(rect.x >= arc.x + arc.w);
            let start = ui.app().events.len();
            for (area, phase, x, y) in [
                (arc, PointerPhase::Down, 70.0, 70.0),
                (arc, PointerPhase::Up, 130.0, 70.0),
                (arc, PointerPhase::Down, 10.0, 70.0),
                (arc, PointerPhase::Move, 70.0, 10.0),
                (arc, PointerPhase::Up, 70.0, 10.0),
                (rect, PointerPhase::Down, 70.0, 90.0),
                (rect, PointerPhase::Move, 130.0, 90.0),
                (rect, PointerPhase::Up, 130.0, 90.0),
                (rect, PointerPhase::Down, 70.0, 50.0),
                (rect, PointerPhase::Cancel, 70.0, 50.0),
            ] {
                send(ui, area, phase, x, y);
            }
            assert_eq!(
                ui.app().events[start..],
                [
                    UiEvent::Write {
                        key: "gallery.pair.7.center".into(),
                        value: WriteValue::Trigger
                    },
                    write("gallery.pair.7.preview", 0.0, 1.0),
                    write("gallery.pair.7.preview", 0.5, 1.0),
                    write("gallery.pair.7.commit", 0.5, 1.0),
                    write("gallery.pair.8.preview", 0.5, 1.0),
                    write("gallery.pair.8.preview", 1.0, 1.0),
                    write("gallery.pair.8.commit", 1.0, 1.0),
                    write("gallery.pair.8.preview", 0.5, 0.5),
                    write("gallery.pair.8.cancel", 1.0, 1.0),
                ]
            );
        }
    });
}

#[kithara::test(timeout(Long))]
fn gallery_repaints_each_pair_change_then_goes_idle() {
    mount(&custom::kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        let picture = |ui: &mut Ui<'_, Panel>, value: f32, second: bool| {
            frame(ui);
            let scene = ui.scene().expect("scene");
            ui.complete_frame();
            assert!(!ui.needs_frame());
            let axes = ui.axes("demo/rect").expect("rectangle");
            assert_eq!(
                axes.map(|axis| (axis.target, axis.value, axis.focused)),
                [(8, value, !second), (8, value, second)]
            );
            let x = 10.0 + 120.0 * f64::from(value);
            let y = 10.0 + 80.0 * f64::from(value);
            let (w, h) = if second { (1.0, 3.0) } else { (3.0, 1.0) };
            let mut marker = Scene::new();
            marker.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::WHITE,
                None,
                &RoundedRect::new(x - 5.0, y - 5.0, x + 5.0, y + 5.0, 5.0),
            );
            marker.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::BLACK,
                None,
                &Rect::new(x - w, y - h, x + w, y + h),
            );
            let expected = &marker.encoding().path_data;
            assert!(
                scene
                    .encoding()
                    .path_data
                    .windows(expected.len())
                    .any(|part| part == expected),
                "marker at {x},{y}, second={second}"
            );
            scene.encoding().path_data.clone()
        };
        send(ui, rect, PointerPhase::Down, 10., 10.);
        let first = picture(ui, 0.0, false);
        send(ui, rect, PointerPhase::Move, 130., 90.);
        let preview = picture(ui, 1.0, false);
        assert_ne!(first, preview);
        send(ui, rect, PointerPhase::Up, 130., 90.);
        let accepted = picture(ui, 1.0, false);
        assert_eq!(accepted, preview);
        send(ui, rect, PointerPhase::Down, 10., 10.);
        assert_ne!(picture(ui, 0.0, false), accepted);
        send(ui, rect, PointerPhase::Cancel, 10., 10.);
        assert_eq!(picture(ui, 1.0, false), accepted);
        ui.input(Input::KeyPressed {
            key: Key::Space,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.needs_frame());
        let focused = picture(ui, 1.0, true);
        assert_ne!(focused, accepted);
        assert_eq!(picture(ui, 1.0, true), focused);
    });
}
