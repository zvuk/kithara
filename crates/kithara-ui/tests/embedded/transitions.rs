use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Pt,
    interact::{Input, PointerPhase, mouse},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::presentation::{AdmissionError, TransitionError},
};

#[path = "../support/transition.rs"]
mod fixture;

#[kithara::test(timeout(Long))]
fn invalid_stage_preserves_the_visible_document_and_reports_once() {
    let resolver = fixture::documents();
    let endpoints = MapEndpoints::default();
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.render().unwrap();
    ui.complete_frame();
    let original = ui.rect_of("demo/title").unwrap();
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
    assert_eq!(ui.rect_of("demo/title"), Some(original));
}

#[kithara::test(timeout(Long))]
fn the_final_sample_survives_until_display_and_then_rests() {
    let resolver = fixture::documents();
    let endpoints = MapEndpoints::default();
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.render().unwrap();
    ui.complete_frame();
    ui.app().selected.set(1);
    ui.frame(Duration::from_secs(8));
    assert!(ui.take_transition_error().is_none());
    ui.render().unwrap();
    assert!(ui.complete_frame());
    ui.frame(Duration::from_secs(1));
    assert!(ui.needs_frame());
    ui.render().unwrap();
    assert!(ui.needs_frame());
    assert!(!ui.complete_frame());
    for _ in 0..2 {
        ui.frame(Duration::ZERO);
        assert!(!ui.needs_frame());
        assert_eq!(ui.next_transition_deadline(), None);
    }
}

#[kithara::test(timeout(Long))]
fn visibility_changes_keep_the_stage_slot_and_ignore_a_late_release() {
    let mut resolver = fixture::documents();
    resolver.insert(
        "first.module.ron",
        r#"(schema:"kithara.module",version:1,id:"buttons",chrome:Plain,
        root:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
        Optional(id:"panel",hidden:Model(id:"fixture.hidden"),
        child:Object(id:"card",layer:Some("art"),child:Button(id:"fire",label:"Go",
        write:Command(id:"fixture.fire"),size:(w:Fixed(64.0),h:Fixed(48.0)))))]))"#,
    );
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Model,
        "fixture.hidden",
        EndpointDesc::new(ValueKind::Bool),
    );
    endpoints.insert(
        EndpointCategory::Command,
        "fixture.fire",
        EndpointDesc::new(ValueKind::Trigger),
    );
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.render().unwrap();
    ui.complete_frame();
    let at = Some(Pt { x: 6., y: 24. });
    ui.input(Input::Pointer(mouse(PointerPhase::Down, at)));
    assert_eq!(ui.app().actions, 1);
    for hidden in [true, false] {
        ui.app().hidden.set(hidden);
        ui.frame(Duration::ZERO);
        ui.render().unwrap();
        ui.complete_frame();
        let bounds = ui.rect_of("demo/fire").unwrap();
        assert_eq!(
            (bounds.w, bounds.h),
            if hidden { (0., 0.) } else { (64., 48.) }
        );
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
    let mut resolver = fixture::documents();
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
    root:Optional(id:"holder",hidden:Model(id:"fixture.hidden"),
    child:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
    Object(id:"card",layer:Some("art"),transform:(position:(40.0,0.0)),
    child:Text(id:"title",label:"Wide",size:(w:Fixed(64.0),h:Fixed(48.0))))])))"#,
    );
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Model,
        "fixture.hidden",
        EndpointDesc::new(ValueKind::Bool),
    );
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.render().unwrap();
    ui.complete_frame();
    ui.app().hidden.set(true);
    ui.try_resize((200, 64), 1.0).unwrap();
    ui.render().unwrap();
    ui.complete_frame();
    ui.app().hidden.set(false);
    ui.frame(Duration::ZERO);
    ui.render().unwrap();
    ui.complete_frame();
    assert!(ui.take_transition_error().is_none());
    let bounds = ui.rect_of("demo/title").unwrap();
    assert_eq!(bounds.x, 40.);
    assert_eq!(
        ui.local_point(
            "demo/title",
            Pt {
                x: 46.,
                y: bounds.y + 4.
            }
        )
        .unwrap()
        .x,
        6.
    );
}
