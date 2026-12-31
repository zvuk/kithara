use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Pt,
    interact::{Input, PointerPhase, mouse},
    render::presentation::{AdmissionError, TransitionError},
};

#[path = "../support/transition.rs"]
mod fixture;

#[kithara::test(timeout(Long))]
fn rejection_keeps_the_source_live_until_hiding_it_retires_the_press() {
    let (resolver, endpoints) = fixture::documents(true);
    let mut ui = fixture::mount(&resolver, &endpoints);
    let original = ui.rect_of("demo/fire").unwrap();
    ui.app().selected.set(2);
    ui.frame(Duration::ZERO);
    let rejected = ui.take_transition_error().unwrap();
    assert_eq!(rejected.scope, "demo/deck");
    assert_eq!(rejected.revision, 1);
    assert!(matches!(
        rejected.cause,
        AdmissionError::Plan(TransitionError::Duplicate { .. })
    ));
    ui.frame(Duration::ZERO);
    assert!(ui.take_transition_error().is_none());
    assert_eq!(ui.rect_of("demo/fire"), Some(original));
    let at = Some(Pt { x: 6., y: 24. });
    ui.input(Input::Pointer(mouse(PointerPhase::Down, at)));
    assert_eq!(ui.app().last.as_deref(), Some("fixture.fire"));
    ui.app().selected.set(0);
    assert_eq!(ui.app().actions, 1);
    for hidden in [true, false] {
        ui.app().hidden.set(hidden);
        ui.frame(Duration::ZERO);
        ui.render().unwrap();
        ui.complete_frame();
        let bounds = ui.rect_of("demo/fire").unwrap();
        let expected = if hidden { (0., 0.) } else { (64., 48.) };
        assert_eq!((bounds.w, bounds.h), expected);
    }
    ui.input(Input::Pointer(mouse(PointerPhase::Up, at)));
    assert_eq!(ui.app().actions, 1);
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        ui.input(Input::Pointer(mouse(phase, at)));
    }
    assert_eq!(ui.app().actions, 2);
    assert_eq!(ui.app().last.as_deref(), Some("fixture.fire"));
}

#[kithara::test(timeout(Long))]
fn a_keyed_stage_can_appear_in_the_wide_branch_after_mount() {
    let (mut resolver, endpoints) = fixture::documents(false);
    resolver.insert("first.ron",r#"(schema:"kithara.layout",version:1,id:"first",
    root:Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),
    base:Module(instance:"small",source:"plain.module.ron"),
    steps:[(from:160.0,node:Module(instance:"demo",source:"first.module.ron",size:(w:Fill,h:Fill)))]))"#);
    resolver.insert(
        "plain.module.ron",
        r#"(schema:"kithara.module",version:1,id:"narrow",chrome:Plain,
    root:Text(id:"small",label:"Small"))"#,
    );
    resolver.insert(
        "first.module.ron",
        r#"(schema:"kithara.module",version:1,id:"wide",chrome:Plain,
    root:Column(pad:0.0,gap:0.0,size:(w:Fill,h:Fill),children:[Optional(id:"holder",hidden:Model(id:"fixture.hidden"),
    child:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
    Object(id:"card",layer:Some("art"),transform:(position:(40.0,0.0)),
    child:Text(id:"title",label:"Wide",size:(w:Fixed(64.0),h:Fixed(48.0))))]))]))"#,
    );
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.app().hidden.set(true);
    ui.try_resize((200, 64), 1.0).unwrap();
    ui.render().unwrap();
    ui.complete_frame();
    assert!(ui.rect_of("demo/title").is_none_or(|r| r.w == 0.));
    ui.app().hidden.set(false);
    ui.frame(Duration::ZERO);
    ui.render().unwrap();
    ui.complete_frame();
    assert!(ui.take_transition_error().is_none());
    let bounds = ui.rect_of("demo/title").unwrap();
    assert_eq!(bounds.x, 40.);
    let y = bounds.y + 4.;
    let point = Pt { y, x: 46. };
    assert_eq!(ui.local_point("demo/title", point).unwrap().x, 6.);
}
