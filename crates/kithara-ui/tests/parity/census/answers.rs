use kithara_test_utils::kithara;
use kithara_ui::{
    app::Ui,
    draw::Pt,
    interact::{Input, MOUSE, PointerInput, PointerPhase, Scroll},
    render::Skin,
};
use num_traits::cast::AsPrimitive;

use super::{
    fixture::{CONTROL, Census, Fixture, HEIGHT, WIDTH, skin},
    named::{Answer, KEYS, Named, ROWS, handed_over},
    table::CONTROL_CENSUS,
};
use crate::immediate::Immediate;

#[kithara::test]
#[case::wave(
    r#"Wave(id:"control",read:Model(id:"demo.wave"),write:Parameter(id:"demo.seek"))"#,
    Named::Press
)]
#[case::volume(r#"Fader(id:"control",size:(w:Fill,h:Fill),style:Volume,read:Parameter(id:"player.output.volume"),write:Parameter(id:"player.output.volume"))"#, Named::Wheel)]
fn masked_stage_keeps_hosted_input(#[case] control: &str, #[case] gesture: Named) {
    let skin = skin();
    let play = |dx: f32| {
        let root = format!(
            r#"Stage(id:"stage",size:(w:Fill,h:Fill),children:[Object(id:"cover",transform:(position:({dx:?},0.)),hit_region:Disk(center:(120.,60.),radius:120.),child:{control})])"#
        );
        let doc = Fixture::new(&root).compiled();
        let mut host = Immediate::mount(Census::new(&skin), &doc, &skin, (WIDTH, HEIGHT));
        let x = 120. + dx;
        assert!(played(gesture, &mut host, Pt { x, y: 60. }).took);
        host.app().published().to_vec()
    };
    let events = play(0.);
    assert_eq!(events.len(), 1);
    assert_eq!(events, play(30.));
}

const TRAVEL: f32 = 24.0;

struct Retained<'a> {
    ui: Ui<'a, Census<'a>>,
    counted: usize,
    picture: Vec<u32>,
}

impl<'a> Retained<'a> {
    fn new(mut ui: Ui<'a, Census<'a>>) -> Self {
        let picture = picture(&mut ui);
        Self {
            ui,
            picture,
            counted: 0,
        }
    }

    /// The point a fraction across and down the box where the control was
    /// laid out.
    ///
    /// Window chrome answers before the tree and has no document leaf. The
    /// window center hits it because chrome is the only item mounted.
    fn aim(&self, across: f32, down: f32) -> Pt {
        self.ui.rect_of(CONTROL).map_or_else(
            || {
                let (width, height): (f32, f32) = (WIDTH.as_(), HEIGHT.as_());
                Pt {
                    x: width * across,
                    y: height * down,
                }
            },
            |rect| Pt {
                x: rect.x + rect.w * across,
                y: rect.y + rect.h * down,
            },
        )
    }

    fn click(&mut self, at: Pt, clicks: u8) -> Answer {
        let down = self.pointer(at, PointerPhase::Down, clicks);
        down.or(self.pointer(at, PointerPhase::Up, clicks))
    }

    /// Hands the host one event and says what came of it that anything
    /// outside the host can see.
    ///
    /// Neither observable works alone. A control can change only what it shows
    /// (a scrolled table or gripped knob), or publish without redrawing.
    fn feed(&mut self, input: Input<'_>) -> Answer {
        self.ui.input(input);
        let published = self.ui.app().published().len();
        let acted = published > self.counted;
        self.counted = published;
        let picture = picture(&mut self.ui);
        let took = picture != self.picture;
        self.picture = picture;
        Answer { acted, took }
    }

    /// Plays one gesture at one point and says what the document did with it.
    ///
    /// The hand arrives before the gesture starts, so hover drawing is not read
    /// as an answer.
    fn play(&mut self, named: Named, at: Pt) -> Answer {
        self.pointer(at, PointerPhase::Move, 1);
        match named {
            Named::Press => self.click(at, 1),
            Named::Drag => {
                self.pointer(at, PointerPhase::Down, 1);
                let first = self.pointer(
                    Pt {
                        x: at.x + 2.0,
                        y: at.y,
                    },
                    PointerPhase::Move,
                    1,
                );
                first.or(self.pointer(
                    Pt {
                        x: at.x + TRAVEL,
                        y: at.y - 1.0,
                    },
                    PointerPhase::Move,
                    1,
                ))
            }
            Named::Wheel => {
                self.pointer(at, PointerPhase::Move, 1);
                self.feed(Input::Wheel(Scroll::Lines { x: 0.0, y: -2.0 }))
            }
            Named::DoubleClick => {
                let first = self.click(at, 1);
                let second = self.click(at, 2);
                Answer {
                    acted: second.acted && !first.acted,
                    took: false,
                }
            }
            Named::Keyboard => {
                self.click(at, 1);
                KEYS.iter().fold(Answer::default(), |answer, (stroke, _)| {
                    answer.or(self.feed(stroke.retained()))
                })
            }
        }
    }

    fn pointer(&mut self, at: Pt, phase: PointerPhase, clicks: u8) -> Answer {
        self.feed(Input::Pointer(PointerInput::new(
            MOUSE,
            None,
            phase,
            Some(at),
            clicks,
        )))
    }
}

fn picture(ui: &mut Ui<'_, Census<'_>>) -> Vec<u32> {
    let frame = ui
        .render()
        .unwrap_or_else(|error| panic!("the census row must draw: {error}"));
    ui.complete_frame();
    let encoding = frame.scene().encoding();
    let placed = encoding.transforms.iter().flat_map(|transform| {
        transform
            .matrix
            .iter()
            .chain(&transform.translation)
            .map(|value| value.to_bits())
    });
    encoding
        .path_data
        .iter()
        .chain(&encoding.draw_data)
        .copied()
        .chain(placed)
        .collect()
}

fn retained(named: Named, control: &str, skin: &Skin) -> Answer {
    const AIMS: &[f32] = &[0.25, 0.5, 0.75];

    let fixture = Fixture::new(control);
    let mut answer = Answer::default();
    for across in AIMS {
        for down in AIMS {
            let mut host = Retained::new(fixture.mount(skin));
            let at = host.aim(*across, *down);
            answer = answer.or(host.play(named, at));
        }
    }
    answer
}

/// Plays one gesture at one point and says what the document did with it.
///
/// A drag is measured by travel, not its starting press. Counting the press
/// would accept a dropped move. The retained driver discards the press too.
///
/// Travel uses two moves because a recognizer can spend the first fixing an
/// anchor. A single move stays below every threshold by construction.
fn played(named: Named, host: &mut Immediate<'_, Census<'_>>, at: Pt) -> Answer {
    match named {
        Named::Press => {
            let took = host.click_at(at);
            Answer {
                took,
                acted: !host.app().published().is_empty(),
            }
        }
        Named::Drag => {
            host.press_at(at);
            let started = host.app().published().len();
            let frames = host.frames();
            let first = host.hover_at(Pt {
                x: at.x + 2.0,
                y: at.y,
            });
            let second = host.hover_at(Pt {
                x: at.x + TRAVEL,
                y: at.y - 1.0,
            });
            Answer {
                acted: host.app().published().len() > started,
                took: first || second || host.frames() > frames,
            }
        }
        Named::Wheel => {
            let took = host.wheel_at(at, -2.0);
            Answer {
                took,
                acted: !host.app().published().is_empty(),
            }
        }
        Named::DoubleClick => {
            host.click_at(at);
            let single = host.app().published().len();
            host.click_at(at);
            Answer {
                acted: single == 0 && host.app().published().len() > single,
                took: false,
            }
        }
        Named::Keyboard => {
            host.click_at(at);
            let focused = host.app().published().len();
            let took = KEYS.iter().fold(false, |taken, (stroke, code)| {
                host.key_at(at, stroke.immediate(), *code) || taken
            });
            Answer {
                took,
                acted: host.app().published().len() > focused,
            }
        }
    }
}

/// Drives the same gesture over the whole window on the immediate host.
///
/// The retained driver aims at the laid-out box from its kept tree. The
/// immediate host keeps no tree. Borrowing the other box would misread layout
/// differences as gesture bugs. This sweeps the window instead, and any hit
/// counts.
fn driven_immediate(named: Named, control: &str, skin: &Skin) -> Answer {
    const SWEEP: f32 = 4.0;

    let ui = Fixture::new(control).compiled();
    let (width, height): (f32, f32) = (WIDTH.as_(), HEIGHT.as_());
    let reach = match named {
        Named::Drag => TRAVEL,
        Named::Press | Named::Wheel | Named::DoubleClick | Named::Keyboard => 0.0,
    };
    let mut y = SWEEP / 2.0;
    while y < height {
        let mut x = SWEEP / 2.0;
        while x + reach < width {
            let mut host = Immediate::mount(Census::new(skin), &ui, skin, (WIDTH, HEIGHT));
            let answer = played(named, &mut host, Pt { x, y });
            if !answer.silent() {
                return answer;
            }
            x += SWEEP;
        }
        y += SWEEP;
    }
    Answer::default()
}

#[kithara::test]
fn every_control_answers_the_pointer_gesture_it_names_on_the_retained_host() {
    let skin = skin();

    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (row, (_, _, control)) in ROWS.iter().zip(CONTROL_CENSUS) {
        for named in Named::ALL {
            if !named.declared_by(row.gestures) {
                continue;
            }
            let answers = !retained(named, control, &skin).silent();
            observed.push(format!("{} {named:?}: {answers}", row.name));
            expected.push(format!(
                "{} {named:?}: {}",
                row.name,
                !handed_over(row.name, named)
            ));
        }
    }

    assert_eq!(
        observed, expected,
        "the retained host answers a different set of pointer gestures than the controls name"
    );
}

#[kithara::test(timeout(Long))]
fn every_control_answers_the_pointer_gesture_it_names_on_the_immediate_host() {
    let skin = skin();

    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (row, (_, _, control)) in ROWS.iter().zip(CONTROL_CENSUS) {
        for named in Named::ALL {
            if !named.declared_by(row.gestures) {
                continue;
            }
            let answers = !driven_immediate(named, control, &skin).silent();
            observed.push(format!("{} {named:?}: {answers}", row.name));
            expected.push(format!(
                "{} {named:?}: {}",
                row.name,
                !handed_over(row.name, named)
            ));
        }
    }

    assert_eq!(
        observed, expected,
        "the immediate host answers a different set of pointer gestures than the controls name"
    );
}
