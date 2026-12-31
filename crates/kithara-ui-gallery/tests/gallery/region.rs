use std::{cell::RefCell, rc::Rc};

use iced::{
    Color, Event, Pixels, Point, Size, Theme,
    advanced::{
        clipboard,
        graphics::Viewport,
        mouse::Cursor,
        renderer::{self, Headless as _},
    },
    keyboard::{
        self, Location, Modifiers,
        key::{Code, Named, Physical},
    },
    mouse::{self, Button},
    touch::{Event as Touch, Finger},
    window,
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_runtime::{UserInterface, user_interface::Cache};
use iced_tiny_skia::Renderer as TinySkiaRenderer;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::compile,
    draw::{DrawCmd, DrawListBuilder, Geom, Rect},
    interact::{Hit, Input, Outcome},
    region::Edit,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        Clock, Ctx, CustomSkin, Published, ReadValue, Reads, UiEvent, WriteValue,
        custom::{CustomKinds, CustomWidget, Size2, SizeLimits, TextMeasurer},
        fonts::{SANS, load_once},
        tree,
    },
    source::MemResolver,
    view,
};
use kithara_ui_gallery::custom;

const ENTRY: &str = "region.klayout.ron";

fn documents(button: bool) -> (MapEndpoints, MemResolver) {
    region_documents(button, false)
}

fn region_documents(button: bool, moving: bool) -> (MapEndpoints, MemResolver) {
    let mut registry = MapEndpoints::default();
    for (category, key, kind) in [
        (EndpointCategory::Model, "fixture.open", ValueKind::Bool),
        (
            EndpointCategory::Command,
            "fixture.close",
            ValueKind::Trigger,
        ),
    ] {
        registry.insert(category, key, EndpointDesc::new(kind));
    }
    let mut resolver = MemResolver::default();
    resolver.insert(ENTRY,r#"(schema:"kithara.layout",version:1,id:"region",root:Module(instance:"demo",source:"region.kmodule.ron",size:(w:Fill,h:Fill)))"#);
    let envelope =
        r#"Custom(id:"envelope",kind:"region-envelope",size:Some((w:Fill,h:Fixed(80.0))))"#;
    let envelope = if moving {
        registry.insert(
            EndpointCategory::Model,
            "deck.playback.position_normalized",
            EndpointDesc::new(ValueKind::Scalar),
        );
        format!(
            r#"Object(id:"moving",to:(position:(8.0,0.0)),phase:Model(id:"deck.playback.position_normalized"),child:{envelope})"#
        )
    } else {
        envelope.to_owned()
    };
    let module = format!(
        r#"(schema:"kithara.module",version:1,id:"regions",chrome:Plain,
    root:Column(size:(w:Fill,h:Fill),gap:0.0,pad:0.0,children:[
        Modal(id:"veil",open:Model(id:"fixture.open"),close:Command(id:"fixture.close"),content:Column(id:"surface",size:(w:Fixed(60.0),h:Fixed(40.0)),gap:0.0,pad:0.0,children:[Button(id:"inside",label:"Close",write:Command(id:"fixture.close"),size:(w:Fill,h:Fill))])),
        Custom(id:"wave",kind:"region-wave",size:Some((w:Fill,h:Fixed(80.0)))),
        {envelope},
    ]))"#
    );
    let controls = r#"(schema:"kithara.module",version:1,id:"regions",chrome:Plain,
    root:Stage(id:"stack",size:(w:Fill,h:Fill),children:[
        Custom(id:"wave",kind:"region-wave",size:Some((w:Fill,h:Fixed(80.0)))),
        Button(id:"other",label:"B",write:Command(id:"fixture.close"),size:(w:Fixed(40.0),h:Fixed(40.0))),
    ]))"#;
    resolver.insert(
        "region.kmodule.ron",
        if button { controls } else { &module },
    );
    (registry, resolver)
}

#[derive(Default)]
struct Page {
    position: f64,
    open: bool,
    writes: Vec<(String, WriteValue)>,
}

impl Reads for Page {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fixture.open" => Some(ReadValue::Bool(self.open)),
            "deck.playback.position_normalized" => Some(ReadValue::Scalar(self.position)),
            _ => None,
        }
    }
}

fn expected() -> Vec<(String, WriteValue)> {
    [
        ("preview.Fade.Min", WriteValue::Range(31., 50.)),
        ("commit.Fade.Min", WriteValue::Range(31., 50.)),
        ("preview.Fade.Min", WriteValue::Range(32., 50.)),
        ("commit.Fade.Min", WriteValue::Range(32., 50.)),
        ("commit.Fade.Min", WriteValue::Range(33., 50.)),
        ("preview.Fade.Min", WriteValue::Range(34., 50.)),
        ("cancel.Fade.Min", WriteValue::Trigger),
    ]
    .into_iter()
    .map(|(key, value)| (format!("gallery.region.{key}"), value))
    .collect()
}

fn press() -> Event {
    Event::Mouse(mouse::Event::ButtonPressed(Button::Left))
}

fn press_at(send: &mut impl FnMut(Event, f32, f32), x: f32, y: f32) {
    send(moved(x, y), x, y);
    send(press(), x, y);
}

fn release() -> Event {
    Event::Mouse(mouse::Event::ButtonReleased(Button::Left))
}

fn moved(x: f32, y: f32) -> Event {
    Event::Mouse(mouse::Event::CursorMoved {
        position: Point::new(x, y),
    })
}

fn right() -> Event {
    let key = keyboard::Key::Named(Named::ArrowRight);
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: Physical::Code(Code::ArrowRight),
        location: Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gesture {
    Mouse,
    Modal,
    Trim,
    Touch,
    Focus,
    Draw,
}

fn touch_events() -> [Touch; 6] {
    let id = Finger(9);
    let [a, b, c] = [50., 55., 60.].map(|x| Point::new(x, 81.));
    [
        Touch::FingerPressed { id, position: a },
        Touch::FingerMoved { id, position: b },
        Touch::FingerLifted { id, position: b },
        Touch::FingerPressed { id, position: b },
        Touch::FingerMoved { id, position: c },
        Touch::FingerLost { id, position: c },
    ]
}

struct MarkerProbe {
    demo: custom::RegionDemo,
    markers: Rc<RefCell<Vec<f32>>>,
}

impl CustomWidget for MarkerProbe {
    type Action = Edit;

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &CustomSkin,
    ) {
        let mut frame = list.child();
        self.demo.paint(&mut frame, text, bounds, skin);
        let frame = frame.finish();
        let [DrawCmd::Clip { list: layer, .. }] = frame.commands() else {
            panic!()
        };
        let metrics = &builtin::skins()[1].range;
        let marker = layer.commands().iter().find_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Rect(r),
                ..
            } if r.w == metrics.thumb_width && r.h == metrics.thumb_height => Some(r.x + r.w / 2.),
            _ => None,
        });
        self.markers.borrow_mut().push(marker.expect("fade marker"));
        list.clip(bounds, frame);
    }

    delegate::delegate! {
        to self.demo {
            fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Edit>;
            fn measure(&mut self, text: &mut TextMeasurer<'_>, limits: SizeLimits) -> Size2;
        }
    }
}

fn marker_kinds(frames: Rc<RefCell<Vec<f32>>>) -> CustomKinds {
    custom::kinds().with(
        "region-envelope",
        move || MarkerProbe {
            demo: custom::RegionDemo::envelope(),
            markers: Rc::clone(&frames),
        },
        |edit| UiEvent::Write {
            key: match edit {
                Edit::Preview(_) => "preview",
                Edit::Commit(_) => "commit",
                Edit::Cancel(..) => "cancel",
            }
            .to_owned(),
            value: WriteValue::Trigger,
        },
    )
}

fn iced_writes(scale: f32, gesture: Gesture) -> Vec<(String, WriteValue)> {
    const BOUNDS: Rect = Rect {
        x: 0.,
        y: 0.,
        w: 200.,
        h: 160.,
    };

    let (registry, resolver) = documents(gesture == Gesture::Focus);
    let ui = compile(
        ENTRY,
        &resolver,
        &registry,
        builtin::skin_doc(),
        builtin::text_doc(),
        custom::config(),
        &view::EMPTY,
    )
    .expect("region document must compile");
    let markers = Rc::new(RefCell::new(Vec::new()));
    let kinds = if gesture == Gesture::Modal {
        marker_kinds(Rc::clone(&markers))
    } else {
        custom::kinds()
    };
    let mut page = Page::default();
    load_once().expect("toolkit fonts must load");
    let mut renderer = FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.)));
    let physical = if scale == 1. {
        Size::new(200, 160)
    } else {
        Size::new(400, 320)
    };
    let viewport = Viewport::with_physical_size(physical, scale);
    let mut cache = Cache::default();
    for open in [false, true] {
        page.open = open;
        let ctx = Ctx::new(
            &ui,
            &page,
            &view::EMPTY,
            builtin::skin().document(),
            Clock::default(),
        )
        .with_kinds(&kinds)
        .with_viewport(Some(BOUNDS));
        let content = tree::render(&ui.root, ctx, builtin::skin());
        let mut host = UserInterface::build(content, viewport.logical_size(), cache, &mut renderer);
        if gesture == Gesture::Draw || (gesture == Gesture::Modal && open) {
            host.draw(
                &mut renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                Cursor::Unavailable,
            );
        }
        if gesture == Gesture::Draw {
            let pixels = renderer.screenshot(
                viewport.physical_size(),
                viewport.scale_factor(),
                Color::BLACK,
            );
            let (rgba, remainder) = pixels.as_chunks::<4>();
            assert!(remainder.is_empty());
            assert!(
                rgba[rgba.len() * 9 / 10..]
                    .iter()
                    .any(|pixel| pixel[..3] != [0, 0, 0])
            );
            break;
        }
        if gesture == Gesture::Modal && open {
            assert_eq!(*markers.borrow(), [70., 50.]);
        }
        let mut messages = Vec::new();
        let mut send = |event, x, y| {
            let _ = host.update(
                std::slice::from_ref(&event),
                if matches!(event, Event::Touch(_)) {
                    Cursor::Unavailable
                } else {
                    Cursor::Available(Point::new(x, y))
                },
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
        };
        if open {
            for _ in 0..2 {
                send(
                    Event::Window(window::Event::RedrawRequested(iced::time::Instant::now())),
                    70.,
                    81.,
                );
            }
            send(release(), 70., 81.);
            send(right(), 70., 81.);
        } else if gesture == Gesture::Modal {
            press_at(&mut send, 50., 81.);
            send(moved(70., 81.), 70., 81.);
            host.draw(
                &mut renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                Cursor::Unavailable,
            );
        } else if gesture == Gesture::Touch {
            for event in touch_events() {
                send(Event::Touch(event), 0., 0.);
            }
        } else if gesture == Gesture::Focus {
            press_at(&mut send, 50., 1.);
            send(moved(55., 1.), 55., 1.);
            send(release(), 55., 1.);
            press_at(&mut send, 10., 10.);
            send(release(), 10., 10.);
            send(right(), 50., 1.);
            assert!(messages.iter().any(
                |message| matches!(message, Published::Gesture { path, .. } if path == "demo/other")
            ));
        } else if gesture == Gesture::Trim {
            for (start, end, y) in [(0., 175., 70.), (125., -50., 70.), (50., 55., 1.)] {
                press_at(&mut send, start, y);
                send(moved(end, y), end, y);
                send(release(), end, y);
            }
        } else {
            for (y, end) in [(1., 55.), (81., 60.)] {
                press_at(&mut send, 50., y);
                send(moved(end, y), end, y);
                send(release(), end, y);
            }
            send(right(), 50., 1.);
            press_at(&mut send, 65., 81.);
            send(moved(70., 81.), 70., 81.);
        }
        cache = host.into_cache();
        for message in messages {
            if let Published::Host(UiEvent::Write { key, value }) = message {
                page.writes.push((key, value));
            }
        }
        if !matches!(gesture, Gesture::Mouse | Gesture::Modal) {
            break;
        }
    }
    page.writes
}

#[kithara::test(timeout(Long))]
fn first_modal_draw_restores_the_accepted_region_before_update() {
    assert_eq!(
        iced_writes(1., Gesture::Modal),
        [
            ("preview".to_owned(), WriteValue::Trigger),
            ("cancel".to_owned(), WriteValue::Trigger),
        ]
    );
}

#[kithara::test(timeout(Long))]
fn iced_gallery_delivers_only_focused_edits_and_cancels_on_modal_takeover() {
    for scale in [1., 2.] {
        assert_eq!(iced_writes(scale, Gesture::Mouse), expected());
    }
}

#[kithara::test(timeout(Long))]
fn iced_touch_edits_and_cancels_without_a_cursor() {
    let edits = expected();
    assert_eq!(
        iced_writes(1., Gesture::Touch),
        [&edits[..3], &edits[6..]].concat()
    );
}

#[kithara::test(timeout(Long))]
fn iced_button_takes_keyboard_focus_from_region() {
    let writes = iced_writes(1., Gesture::Focus);
    assert_eq!(writes, expected()[..2]);
}

#[kithara::test(timeout(Long))]
fn iced_region_paints_to_the_physical_bottom_at_each_scale() {
    for scale in [1., 2.] {
        iced_writes(scale, Gesture::Draw);
    }
}

#[kithara::test(timeout(Long))]
fn widening_trim_restores_fade_durations() {
    let writes = iced_writes(1., Gesture::Trim);
    assert_eq!(writes.len(), 6);
    assert_eq!(writes[1].1, WriteValue::Range(45., 90.));
    assert_eq!(writes[3].1, WriteValue::Range(10., 90.));
    assert_eq!(writes[5].1, WriteValue::Range(31., 50.));
}

#[cfg(feature = "masonry")]
mod retained {
    use kithara_platform::time::Duration;
    use kithara_ui::{
        app::{App, Config, Ui},
        draw::Pt,
        interact::{Input, Key, Modifiers, PointerPhase, mouse},
        render::Skin,
    };

    use super::{
        ENTRY, Page, ReadValue, Reads, Rect, UiEvent, WriteValue, builtin, custom, documents,
        expected, kithara,
    };

    impl App for Page {
        fn document(&self) -> &str {
            ENTRY
        }

        fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
            with(self)
        }

        fn skin(&self) -> &Skin {
            builtin::skin()
        }

        fn tick(&mut self) {
            self.position = 1. - self.position;
        }

        fn update(&mut self, event: UiEvent) {
            if let UiEvent::Write { key, value } = event {
                if value == WriteValue::Range(34., 50.) {
                    self.open = true;
                } else if key == "fixture.close" {
                    self.open = false;
                }
                self.writes.push((key, value));
            }
        }
    }

    #[kithara::test(timeout(Long))]
    fn masonry_gallery_delivers_only_focused_edits_and_cancels_on_modal_takeover() {
        let (registry, resolver) = documents(false);
        let kinds = custom::kinds();
        for (size, scale) in [((200, 160), 1.), ((400, 320), 2.)] {
            let config = Config::builder()
                .endpoints(&registry)
                .resolver(&resolver)
                .kinds(&kinds)
                .text(builtin::text_doc())
                .build();
            let mut ui = Ui::new(Page::default(), config, size, scale).unwrap();
            let before = ui.scene().unwrap();
            ui.frame(Duration::from_millis(16));
            let after = ui.scene().unwrap();
            assert!(matches!(
                ui.app().get("deck.playback.position_normalized"),
                Some(ReadValue::Scalar(1.))
            ));
            assert!(!before.encoding().path_data.is_empty());
            assert_eq!(before.encoding().path_data, after.encoding().path_data);
            assert_eq!(before.encoding().transforms, after.encoding().transforms);
            assert_eq!(before.encoding().draw_data, after.encoding().draw_data);
            let pointer = |phase, x, y| Input::Pointer(mouse(phase, Some(Pt { x, y })));
            for (id, y, end) in [("wave", 0., 55.), ("envelope", 80., 60.)] {
                assert_eq!(
                    ui.rect_of(&format!("demo/{id}")),
                    Some(Rect {
                        x: 0.,
                        y,
                        w: 200.,
                        h: 80.
                    })
                );
                ui.input(pointer(PointerPhase::Down, 50., y + 1.));
                ui.input(pointer(PointerPhase::Move, end, y + 1.));
                ui.input(pointer(PointerPhase::Up, end, y + 1.));
            }
            let right = || Input::KeyPressed {
                key: Key::ArrowRight,
                modifiers: Modifiers::default(),
                text: None,
            };
            ui.input(right());
            ui.input(pointer(PointerPhase::Down, 65., 81.));
            ui.input(pointer(PointerPhase::Move, 70., 81.));
            for _ in 0..2 {
                ui.frame(Duration::from_millis(16));
                ui.scene().unwrap();
            }
            ui.input(pointer(PointerPhase::Up, 70., 81.));
            ui.input(right());
            assert_eq!(ui.app().writes, expected());
        }
    }
}

#[path = "region_parity.rs"]
mod parity;
