use num_traits::{ToPrimitive, cast::AsPrimitive};

use super::custom::{HostAction, Repaint};
pub(crate) use super::{
    painted::Painted,
    projected::{SearchLeaf, TableLeaf, TreeLeaf},
};
use crate::{
    atoms::{
        bar::{brand::Brand, context::Context, fill::Fill, preset::Preset, settings::Settings},
        button::Button,
        chip::Chip,
        chrome::{chevron::ChromeChevron, label::ChromeLabel},
        deck::{clock::Clock, summary::Summary, tempo::Tempo},
        deck_tag::DeckTag,
        design::{
            cell::Cell, crossfader::Crossfader, fader::Fader, meter::Meter, segmented::Segmented,
            select::Select, status_dot::StatusDot, swatch::Swatch,
        },
        icon::glyph::Glyph,
        knob::Knob,
        label::Telemetry,
        nav_item::NavItem,
        painter::{ControlPainter, Labelled},
        picture::{lottie::Lottie, sprite::Sprite},
        pivot::{map::PortalMap, range::Range},
        readout::Readout,
        tab::TabLarge,
        toggle::Binary,
        vu::{StereoMeter, VerticalVu},
        wave::face::Wave,
    },
    draw::{DrawList, Rect},
    interact::{CursorShape, Hit, Input, Outcome},
    render::{ReadValue, StereoLevels, document::Ctx},
};

/// One built-in control mounted as a Masonry leaf.
///
/// Built-ins take this route rather than the public custom-component contract
/// because they need direct cursor and capture ownership, which that contract
/// does not expose.
pub(crate) trait MasonryControl {
    fn accepts_input(&self) -> bool;

    fn cursor(&self, _hit: &Hit) -> CursorShape {
        CursorShape::None
    }

    /// Draws into a box-local list.
    fn draw_list(&mut self, bounds: Rect) -> DrawList;

    /// Draws into a box-local list at the host's device scale factor.
    fn draw_list_at(&mut self, bounds: Rect, _scale: f32) -> DrawList {
        self.draw_list(bounds)
    }

    /// Takes the hover edge the host observed and reports whether the control
    /// now draws differently.
    fn hover(&mut self, _hovered: bool) -> bool {
        false
    }

    fn input(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<HostAction>;

    /// How big the control is on the axes it settles for itself. A zero on an
    /// axis leaves it to the row, which is what a leaf that cannot measure has
    /// always answered on both.
    fn measure(&mut self) -> crate::hosts::solve::Size {
        crate::hosts::solve::Size::ZERO
    }

    /// Whether the pointer resting on this control changes what it draws.
    ///
    /// A control whose gesture belongs to the engine still answers the hand
    /// with its picture, and the host has to ask Masonry for the hover edge on
    /// its behalf: nothing else in the tree would.
    fn reads_pointer(&self) -> bool {
        false
    }

    fn refresh(&mut self, _ctx: Ctx<'_, '_>) -> bool {
        false
    }

    fn repaint(&self) -> Repaint {
        Repaint::None
    }

    /// Takes what the control's endpoint now ctx, and reports whether the
    /// control draws differently for it. This is the one way a mounted control
    /// learns a new value; no control is special-cased anywhere above it.
    fn set_read(&mut self, _value: &ReadValue<'_>) -> bool {
        false
    }
}

#[cfg(test)]
mod table_projection {
    use std::rc::Rc;

    use kithara_test_utils::kithara;

    use super::{MasonryControl, TableLeaf};
    use crate::{
        atoms::table::face::Drawn,
        builtin,
        draw::Rect,
        engine::Engine,
        expand::ControlSpec,
        hosts::hosted::{HostedControlPlan, Resolving, TablePlan},
        masonry::hosted::{MasonryHostedState, TableProjection},
        module::{TableColumn, TableColumnStyle},
        render::{ReadValue, Reads, document::probe},
    };

    struct Silent;

    impl Reads for Silent {
        fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
            None
        }
    }

    struct MissingEngineProjection {
        engine: Engine,
        bounds: Rect,
    }

    impl TableProjection for MissingEngineProjection {
        fn project(&self, plan: &TablePlan<MasonryHostedState>) -> Option<Drawn> {
            plan.view(&self.engine, None, self.bounds)
        }

        fn reconcile(&self) {}
    }

    #[kithara::test]
    fn table_with_a_missing_engine_entry_draws_nothing() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 120.0,
            w: 240.0,
            x: 0.0,
            y: 0.0,
        };
        let spec = ControlSpec::Table {
            columns: vec![
                TableColumn::new("index", "#", TableColumnStyle::Index, 48.0, false),
                TableColumn::new("name", "NAME", TableColumnStyle::Primary, 192.0, true),
            ],
            columns_state: None,
            status: None,
            frame: crate::module::TableFrame::new(0.0, 0.0, true),
            width: None,
        };
        let cx = Resolving {
            skin,
            ctx: probe(&Silent),
        };
        let Some(HostedControlPlan::Table(plan)) =
            HostedControlPlan::<MasonryHostedState>::resolved(
                "library/tracks",
                &spec,
                None,
                None,
                "",
                cx,
            )
        else {
            panic!("a table spec must resolve to a table plan");
        };
        let plan = *plan;
        let projection: Rc<dyn TableProjection> = Rc::new(MissingEngineProjection {
            bounds,
            engine: Engine::default(),
        });
        plan.bind_projection(Rc::downgrade(&projection));
        let mut leaf = TableLeaf::new(plan, skin);

        assert!(leaf.draw_list(bounds).commands().is_empty());
    }
}

#[cfg(test)]
mod flags {
    use kithara_test_utils::kithara;

    use super::{MasonryControl, Painted};
    use crate::{
        atoms::{
            button::{Button, ButtonConfig, ButtonLabel},
            chip::Chip,
            nav_item::NavItem,
            painter::{ButtonData, Labelled, NavData},
            tab::TabLarge,
        },
        builtin,
        draw::{DrawBuffers, Rect},
        hosts::icons::Mark,
        module::{ButtonStyle, ChipStyle},
        render::{ReadValue, Skin},
    };

    /// Every control whose picture is decided by a flag. A control that ctx a
    /// flag and cannot be told the flag changed can only catch up by being
    /// rebuilt, and a rebuild throws away the gesture the hand is in the middle
    /// of, the pointer capture feeding it, and the run of clicks that makes a
    /// double click. So each one here must answer `set_read` and draw
    /// differently for it.
    #[kithara::test]
    fn a_flag_bound_control_redraws_when_its_endpoint_flips() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 30.0,
            w: 120.0,
            x: 0.0,
            y: 0.0,
        };
        let mark = Mark::Glyph(char::from(lucide_icons::Icon::Disc));
        let labelled = || Labelled {
            active: false,
            label: "MIXER".to_owned(),
        };
        let mounted: [(&str, Box<dyn MasonryControl>); 4] = [
            (
                "Chip",
                Box::new(Painted::pooled(
                    Chip::new(ChipStyle::Deck, skin),
                    labelled(),
                    skin,
                    &DrawBuffers::default(),
                )),
            ),
            (
                "NavItem",
                Box::new(Painted::pooled(
                    NavItem::new(skin, None),
                    NavData {
                        mark,
                        active: false,
                        label: "MIXER".to_owned(),
                    },
                    skin,
                    &DrawBuffers::default(),
                )),
            ),
            (
                "TabLarge",
                Box::new(Painted::pooled(
                    TabLarge::new(skin),
                    labelled(),
                    skin,
                    &DrawBuffers::default(),
                )),
            ),
            ("Button", Box::new(button(skin))),
        ];

        for (name, mut control) in mounted {
            let idle = control.draw_list(bounds);
            assert!(
                control.set_read(&ReadValue::Bool(true)),
                "{name} must report that flipping its endpoint changed its picture"
            );
            assert_ne!(
                idle,
                control.draw_list(bounds),
                "{name} drew the same picture after its endpoint flipped, so only a rebuild \
                 could ever show the new state"
            );
        }
    }

    fn button(skin: &Skin) -> Painted<Button> {
        Painted::pooled(
            Button::new(
                ButtonConfig::builder()
                    .style(ButtonStyle::TransportPrimary)
                    .build(),
                None,
                skin,
            ),
            ButtonData {
                active: false,
                label: ButtonLabel {
                    active: Some("PAUSE".to_owned()),
                    label: "PLAY".to_owned(),
                },
            },
            skin,
            &DrawBuffers::default(),
        )
    }
}

/// What a wave does when its track's shape finally arrives.
#[cfg(test)]
mod analysed {
    use kithara_test_utils::kithara;

    use super::{MasonryControl, Painted};
    use crate::{
        atoms::wave::face::{Drawn, Wave},
        builtin,
        draw::{DrawBuffers, Rect},
        module::WaveStyle,
        render::{ReadValue, Reads, WaveBands, WaveBucket, WaveformView},
    };

    struct NoReads;

    impl Reads for NoReads {
        fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
            None
        }
    }

    /// A deck mounts its wave before the track has been analysed, and the shape
    /// arrives later. A retained wave that could not be told would show an
    /// empty frame until something unrelated rebuilt it.
    #[kithara::test]
    fn a_wave_draws_the_shape_that_arrives_after_it_mounted() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 120.0,
            w: 640.0,
            x: 0.0,
            y: 0.0,
        };
        let mut wave = Painted::pooled(
            Wave::new(WaveStyle::Default, skin),
            Drawn::read(WaveStyle::Default, 1.0, None, &NoReads, ""),
            skin,
            &DrawBuffers::default(),
        );
        let empty = wave.draw_list(bounds);
        let buckets = [
            WaveBucket {
                left: [64, 128, 128, 191],
                right: [64, 128, 128, 191],
            },
            WaveBucket {
                left: [191, 128, 128, 64],
                right: [191, 128, 128, 64],
            },
        ];

        assert!(
            wave.set_read(&ReadValue::Waveform(WaveformView {
                bands: WaveBands::Three,
                buckets: &buckets,
                revision: 0,
                beats: &[],
                downbeats: &[],
                unready: &[],
                bpm: None,
                r#loop: None,
                cues: &[],
            })),
            "a wave handed a shape must report that its picture changed"
        );
        assert_ne!(
            empty,
            wave.draw_list(bounds),
            "the wave drew the same empty frame after its shape arrived"
        );
    }
}

/// What a drag on a retained control counts its travel from.
#[cfg(test)]
mod dragged {
    use std::rc::Rc;

    use kithara_test_utils::kithara;

    use super::{HostAction, MasonryControl, Painted};
    use crate::{
        atoms::{knob::Knob, painter::Captioned},
        builtin,
        draw::{DrawBuffers, Pt, Rect},
        hosts::controls::Draws,
        interact::{Hit, Input, PointerPhase, mouse},
        mount,
        render::{ControlAction, Published, ReadValue},
    };

    mod consts {
        /// How far up the hand walks the knob, as a fraction of its travel.
        pub(super) const STEP: f32 = 0.05;
    }

    fn area() -> Rect {
        Rect {
            h: 40.0,
            w: 40.0,
            x: 0.0,
            y: 0.0,
        }
    }

    /// A relative track counts travel from the value its recognizer was built
    /// with. A retained control is built once and told its new values, so a
    /// recognizer left holding the mounted value walks the knob back to it the
    /// next time a hand touches it.
    #[kithara::test]
    fn a_knob_drags_on_from_the_value_its_endpoint_last_reported() {
        let mut knob = mounted(0.5);

        assert!(knob.set_read(&ReadValue::Scalar(0.9)));
        knob.input(down(20.0), &at(20.0));

        assert!(
            (dragged(&mut knob, 20.0) - 0.95).abs() < 0.001,
            "a knob told its endpoint ctx 0.9 must drag on from there"
        );
    }

    /// And the same the second time a hand touches it: the knob draws what its
    /// own gesture authored, so that is where the next one starts — the
    /// application's answer is a frame behind and may never come at all.
    ///
    /// The second press lands away from the first so the two are not read as a
    /// double click, which would reset the knob instead of dragging it.
    #[kithara::test]
    fn a_knob_drags_on_from_the_value_its_own_last_gesture_set() {
        let mut knob = mounted(0.5);

        knob.input(down(20.0), &at(20.0));
        let first = dragged(&mut knob, 20.0);
        knob.input(up(20.0), &at(20.0));
        knob.input(down(32.0), &at(32.0));

        assert!(
            (dragged(&mut knob, 32.0) - (first + f64::from(consts::STEP))).abs() < 0.001,
            "the second drag must start where the first one left the knob"
        );
    }

    fn mounted(value: f32) -> Painted<Knob> {
        let skin = builtin::skin();
        let control = mount::scalar::knob::host::Knob::builder().build();
        let data = Captioned { value, label: None };
        let grip = control.grip(skin, &data);
        Painted::pooled(control.painter(skin), data, skin, &DrawBuffers::default()).interactive(
            grip,
            "mixer/gain".to_owned(),
            Rc::new(HostAction::new),
            control.index_event(),
        )
    }

    /// What the knob publishes when the hand walks it one step up from `from`.
    fn dragged(knob: &mut Painted<Knob>, from: f32) -> f64 {
        let to = from - builtin::skin().knob.drag_range * consts::STEP;
        knob.input(moved(to), &at(to))
            .value()
            .and_then(|action| action.downcast::<Published>().ok())
            .and_then(|event| match event {
                Published::Gesture {
                    action: ControlAction::SetScalar(value),
                    ..
                } => Some(value),
                _ => None,
            })
            .expect("a move after a press must publish a scalar")
    }

    fn at(y: f32) -> Hit {
        Hit::new(Some(Pt { y, x: 20.0 }), area())
    }

    fn down(y: f32) -> Input<'static> {
        Input::Pointer(mouse(PointerPhase::Down, Some(Pt { y, x: 20.0 })))
    }

    fn moved(y: f32) -> Input<'static> {
        Input::Pointer(mouse(PointerPhase::Move, Some(Pt { y, x: 20.0 })))
    }

    fn up(y: f32) -> Input<'static> {
        Input::Pointer(mouse(PointerPhase::Up, Some(Pt { y, x: 20.0 })))
    }
}

/// The half of the painter contract only a host that keeps its widgets needs.
///
/// A host that rebuilds its tree on every message learns a new value by being
/// rebuilt. A retained host cannot: rebuilding would throw away the gesture the
/// hand is in the middle of, the pointer capture feeding it, and the run of
/// clicks a double click is made of. So it tells the mounted control instead,
/// through here.
pub(crate) trait Retained: ControlPainter {
    /// Puts what the endpoint now ctx into the data this painter draws, and
    /// says whether that changed the picture.
    fn set_read(_data: &mut Self::Data, _value: &ReadValue<'_>) -> bool {
        false
    }
}

impl Retained for Brand {}

impl Retained for Fill {}

impl Retained for Preset {}

impl Retained for Settings {}

impl Retained for Button {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_bool(&mut data.active, value)
    }
}

impl Retained for Chip {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_labelled(data, value)
    }
}

impl Retained for ChromeChevron {}

impl Retained for ChromeLabel {}

impl Retained for Tempo {}

impl Retained for Cell {}

impl Retained for Crossfader {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_scalar(&mut data.value, value)
    }
}

impl Retained for Fader {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_scalar(&mut data.value, value)
    }
}

impl Retained for Meter {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_scalar(data, value)
    }
}

impl Retained for Select {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Text(label) = value else {
            return false;
        };
        if *label == data.label {
            return false;
        }
        data.label = (*label).to_owned();
        true
    }
}

impl Retained for StatusDot {}

impl Retained for Swatch {}

impl Retained for DeckTag {}

impl Retained for Glyph {}

impl Retained for Knob {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_scalar(&mut data.value, value)
    }
}

impl Retained for NavItem {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_bool(&mut data.active, value)
    }
}

impl Retained for Lottie {}

impl Retained for Sprite {}

impl Retained for TabLarge {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_labelled(data, value)
    }
}

impl Retained for Binary {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_bool(data, value)
    }
}

impl Retained for StereoMeter {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_levels(data, value)
    }
}

impl Retained for VerticalVu {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        set_levels(data, value)
    }
}

/// Takes a flag off an endpoint.
pub(crate) fn set_bool(data: &mut bool, value: &ReadValue<'_>) -> bool {
    let ReadValue::Bool(active) = value else {
        return false;
    };
    std::mem::replace(data, *active) != *active
}

/// Takes a fraction off an endpoint, clamped to the unit range every painter
/// draws in.
pub(crate) fn set_scalar(data: &mut f32, value: &ReadValue<'_>) -> bool {
    let ReadValue::Scalar(value) = value else {
        return false;
    };
    let value = AsPrimitive::<f32>::as_(value.clamp(0.0, 1.0));
    std::mem::replace(data, value) != value
}

/// A meter shows the levels it ctx; the scalar it publishes while dragged is
/// its volume, which is the one part of those levels a hand can set.
pub(crate) fn set_levels(data: &mut StereoLevels, value: &ReadValue<'_>) -> bool {
    let levels = match value {
        ReadValue::Stereo(levels) => *levels,
        ReadValue::Scalar(volume) => StereoLevels {
            volume: AsPrimitive::<f32>::as_(volume.clamp(0.0, 1.0)),
            ..*data
        },
        _ => return false,
    };
    std::mem::replace(data, levels) != levels
}

/// A word and a state: the flag decides the picture, and a text endpoint may
/// supply the word.
pub(crate) fn set_labelled(data: &mut Labelled, value: &ReadValue<'_>) -> bool {
    match value {
        ReadValue::Bool(active) => set_bool(&mut data.active, value) || *active != data.active,
        ReadValue::Text(label) => {
            *label != data.label && {
                data.label = (*label).to_owned();
                true
            }
        }
        _ => false,
    }
}

impl Retained for Wave {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Waveform(view) = value else {
            return false;
        };
        data.set_waveform(*view)
    }
}

/// The strip follows the path its own endpoint reports; the scope beside it is
/// the document's list and lands on rebuild.
impl Retained for Context {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Text(breadcrumb) = value else {
            return false;
        };
        std::mem::replace(&mut data.breadcrumb, (*breadcrumb).to_owned()) != data.breadcrumb
    }
}

/// The map is redrawn from the whole snapshot the host reports, because a
/// target list is not a value that can be moved one field at a time: a portal
/// leaving the set and another arriving is one read.
impl Retained for PortalMap {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::PortalMap(view) = value else {
            return false;
        };
        let next = Self::Data::from(*view);
        std::mem::replace(data, next) != *data
    }
}

impl Retained for Range {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Range(next) = value else {
            return false;
        };
        std::mem::replace(data, *next) != *next
    }
}

/// A readout shows what its endpoint last reported; the value is a word by the
/// time it reaches the painter, so a new one is a new word.
impl Retained for Readout {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let next = match value {
            ReadValue::Text(value) => (*value).to_owned(),
            ReadValue::Scalar(value) => format!("{value:.2}"),
            _ => return false,
        };
        std::mem::replace(&mut data.value, next) != data.value
    }
}

/// A reading is the number its endpoint reports; the painter is what turns it
/// into digits, so a new number is all this has to take.
impl Retained for Telemetry {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Scalar(value) = value else {
            return false;
        };
        std::mem::replace(data, *value) != *value
    }
}

/// A clock moves with the track it ctx, and the position is what its own
/// endpoint reports; the duration comes from a sibling and lands on rebuild.
impl Retained for Clock {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Scalar(position) = value else {
            return false;
        };
        std::mem::replace(&mut data.position, *position) != *position
    }
}

/// The picked cell moves with the reading, rounded to a whole cell.
impl Retained for Segmented {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Scalar(value) = value else {
            return false;
        };
        let picked =
            ToPrimitive::to_usize(&value.round()).filter(|index| *index < data.items.len());
        std::mem::replace(&mut data.active, picked) != picked
    }
}

impl Retained for Summary {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Text(title) = value else {
            return false;
        };
        !title.is_empty() && std::mem::replace(&mut data.title, (*title).to_owned()) != data.title
    }
}
