#![cfg(any(feature = "iced", feature = "masonry"))]

use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    draw::{DrawCmd, DrawListBuilder, Geom, Pt},
    interact::{Hit, Input, Key, Modifiers, PointerPhase, mouse, recognizers::Edge},
    region::{Axis, Band, Edit, Editor, Handle, Region, Source},
    render::custom::TextMeasurer,
    shaping::TextContext,
};

#[path = "fixtures/region.rs"]
mod fixture;

use fixture::{AREA, REGION, SOURCE, backdrop};

fn key(key: Key<'static>) -> Input<'static> {
    Input::KeyPressed {
        key,
        modifiers: Modifiers::default(),
        text: None,
    }
}

#[kithara::test]
fn two_skins_and_backdrops_keep_the_same_focus_cursor_and_edit() {
    let mut context = TextContext::new().unwrap();
    let mut text = TextMeasurer::from(&mut context);
    for skin in &builtin::skins()[..2] {
        for audio in [true, false] {
            let mut editor = Editor::new(REGION, Axis::new([20., 60.], 30.).unwrap()).unwrap();
            let idle = Hit::new(None, AREA);
            for name in [
                "Fade start",
                "Fade end",
                "Trim start",
                "Trim end",
                "Fade start",
            ] {
                assert_eq!(editor.input(key(Key::ArrowDown), idle).value(), None);
                assert_eq!(editor.focused().unwrap().name(), name);
            }
            let Some(Edit::Commit(change)) = editor.input(key(Key::ArrowRight), idle).value()
            else {
                panic!()
            };
            assert_eq!(
                change.handle,
                Handle {
                    band: Band::Fade,
                    edge: Edge::Min
                }
            );
            assert_eq!(change.pair, [31., 50.]);
            for (end, x) in [(60., 50.), (40., 100.)] {
                let axis = Axis::new([20., end], 30.).unwrap();
                editor.replace(REGION, axis).unwrap();
                editor.grid(vec![32.], 0.).unwrap();
                let mut list = DrawListBuilder::default();
                editor
                    .paint(&mut list, &mut text, AREA, skin, |layer, frame| {
                        backdrop(layer, frame, skin, audio)
                    })
                    .unwrap();
                let drawing = list.finish();
                let [DrawCmd::Clip { list, .. }] = drawing.commands() else {
                    panic!()
                };
                assert!(
                    list.commands().iter().any(
                        |cmd| matches!(cmd,DrawCmd::Text{content,..} if content=="Fade start")
                    )
                );
                assert!(list.commands().iter().any(|cmd|matches!(cmd,DrawCmd::Fill{geom:Geom::Rect(r),..} if r.w==skin.wave.grid_width && r.x+r.w/2.==axis.x(AREA,32.))));
                for width in [skin.wave.playhead_width, skin.range.thumb_width] {
                    assert!(list.commands().iter().any(|cmd|matches!(cmd,DrawCmd::Fill{geom:Geom::Rect(r),..} if r.w==width && r.x+r.w/2.==x)));
                }
                assert_eq!(editor.display(Band::Fade), REGION.fade);
                assert_eq!(editor.release(), None);
            }
            editor.press(AREA, Pt { x: 100., y: 1. });
            assert_eq!(
                editor.replace(REGION, Axis::new([20., 60.], 30.).unwrap()),
                Ok(None)
            );
            let moved = Input::Pointer(mouse(PointerPhase::Move, Some(Pt { x: 55., y: 50. })));
            assert_eq!(
                editor
                    .input(moved, Hit::new(Some(Pt { x: 55., y: 50. }), AREA))
                    .value(),
                Some(Edit::Preview(change))
            );
            let next = Region {
                source: Source {
                    revision: 8,
                    ..SOURCE
                },
                ..REGION
            };
            assert_eq!(
                editor.replace(next, Axis::new([20., 60.], 30.).unwrap()),
                Ok(Some(Edit::Cancel(SOURCE, change.handle)))
            );
            assert_eq!(editor.release(), None);
        }
    }
}
