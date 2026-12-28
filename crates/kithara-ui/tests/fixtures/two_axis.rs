use kithara_ui::{
    builtin,
    draw::{DrawListBuilder, Pt, Rect},
    ids::SourceUri,
    interact::{Hit, Input, PointerPhase, mouse},
    render::{
        Skin,
        custom::{CustomWidget, PairAction, TwoAxis},
    },
    shaping::FontPolicy,
    skin::load_skin,
    source::Limits,
};

pub(super) fn compare(mut control: TwoAxis) {
    let bounds = Rect {
        x: 0.0,
        y: 0.0,
        w: 140.0,
        h: 100.0,
    };
    let mut previous = None;
    let mut count = 0;
    let resolver = builtin::resolver();
    for path in ["kithara-dark.kskin.ron", "kithara-light.kskin.ron"] {
        let doc = load_skin(&resolver, path, &Limits::default()).expect("skin document");
        let skin = Skin::resolve_with_font_policy(
            doc,
            builtin::text_doc(),
            &SourceUri(path.to_owned()),
            &resolver,
            FontPolicy::Embedded,
        )
        .expect("skin");
        let skin = skin.custom("two-axis");
        let mut list = DrawListBuilder::default();
        control.draw(&mut list, bounds, skin);
        let drawing = list.finish();
        assert_eq!(drawing.commands().len(), 4);
        if let Some(first) = previous {
            assert_ne!(skin.color("ink"), first);
        }
        previous = Some(skin.color("ink"));
        assert_eq!(
            control.handle(bounds),
            Some(Rect {
                x: 65.0,
                y: if count == 0 { 25.0 } else { 5.0 },
                w: 10.0,
                h: 10.0
            })
        );
        let mut trace = Vec::new();
        for (phase, x, y) in [
            (PointerPhase::Down, 70.0, 70.0),
            (PointerPhase::Up, 130.0, 70.0),
            (PointerPhase::Down, 10.0, 70.0),
            (PointerPhase::Move, 70.0, 10.0),
            (PointerPhase::Up, 70.0, 10.0),
            (PointerPhase::Down, 130.0, 70.0),
            (PointerPhase::Cancel, 130.0, 70.0),
        ] {
            let at = Some(Pt { x, y });
            trace.extend(
                control
                    .input(Input::Pointer(mouse(phase, at)), Hit::new(at, bounds))
                    .value(),
            );
        }
        assert_eq!(
            trace,
            [
                PairAction::Activate(7),
                PairAction::Preview(7, [0.0, 1.0]),
                PairAction::Preview(7, [0.5, 1.0]),
                PairAction::Commit(7, [0.5, 1.0]),
                PairAction::Preview(7, [1.0, 1.0]),
                PairAction::Cancel(7, [0.5, 1.0]),
            ]
        );
        count += 1;
    }
    assert_eq!(count, 2);
}
