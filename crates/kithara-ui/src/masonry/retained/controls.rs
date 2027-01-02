use masonry::accesskit::{Node as AccessNode, Role};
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
        knob::{BipolarKnob, Knob},
        label::Telemetry,
        nav_item::NavItem,
        painter::{ControlPainter, Labelled},
        picture::{illustrated::Illustrated, lottie::Lottie, sprite::Sprite},
        pivot::{map::PortalMap, range::Range},
        readout::Readout,
        route::{DualRingKnob, RouteBar, RouteData},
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
pub(crate) trait MasonryControl: std::any::Any {
    fn accepts_input(&self) -> bool;

    fn artwork(&self) -> Option<&crate::render::ArtFrame> {
        None
    }

    fn clear_focus(&mut self) {}

    fn accessible_value(&self) -> Option<&str> {
        None
    }

    fn cursor(&self, _hit: &Hit) -> CursorShape {
        CursorShape::None
    }

    fn describe(&self, _node: &mut AccessNode) {}

    fn draw_list(&mut self, bounds: Rect) -> DrawList;

    fn draw_list_at(&mut self, bounds: Rect, _scale: f32) -> DrawList {
        self.draw_list(bounds)
    }

    fn focused_item(&self) -> Option<usize> {
        None
    }

    fn hover(&mut self, _hovered: bool) -> bool {
        false
    }

    fn hit_test(&self, _hit: Hit) -> bool {
        true
    }

    fn inherit(&mut self, _old: &mut dyn std::any::Any) -> bool {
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
    /// with its picture. The host has to ask Masonry for the hover edge on its
    /// behalf. Nothing else in the tree would ask.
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

    use super::{AccessNode, MasonryControl, Painted, Retained, Role};
    use crate::{
        atoms::{
            button::{Button, ButtonConfig, ButtonLabel},
            chip::Chip,
            knob::{BipolarKnob, BipolarKnobData},
            nav_item::NavItem,
            painter::{ButtonData, Labelled, NavData},
            tab::TabLarge,
        },
        builtin,
        draw::{DrawBuffers, Rect},
        hosts::icons::Mark,
        module::{ButtonStyle, ChipStyle, TabSide},
        render::{ReadValue, Skin},
    };

    #[kithara::test]
    fn a_dial_without_codes_reports_the_amount_and_disabled_state() {
        let knob = BipolarKnob::new(builtin::skin());
        for (position, numeric, value) in [
            (-1.0, -100.0, "-100%"),
            (-0.45, -45.0, "-45%"),
            (-0.1, -10.0, "-10%"),
            (-0.07, -7.0, "-7%"),
            (-0.001, 0.0, "0%"),
            (0.0, 0.0, "0%"),
            (0.07, 7.0, "7%"),
            (0.1, 10.0, "10%"),
            (0.45, 45.0, "45%"),
            (1.0, 100.0, "100%"),
        ] {
            let data = BipolarKnobData {
                position: Some(position),
                disabled: true,
                codes: None,
                dot: false,
                label: Some("FLTR".to_owned()),
            };
            let mut node = AccessNode::new(Role::Slider);
            knob.describe(&data, &mut node);
            assert_eq!(node.label(), Some("FLTR"));
            assert_eq!(node.numeric_value(), Some(numeric));
            assert_eq!(node.value(), Some(value));
            assert!(node.is_disabled());
        }
        let codes = Some(["SND", "OFF", "INS"].map(str::to_owned));
        for (position, numeric, value) in [
            (-0.45, -45.0, "SND 39%"),
            (-0.07, -7.0, "SND 0%"),
            (0.0, 0.0, "OFF"),
            (0.07, 7.0, "INS 0%"),
            (0.45, 45.0, "INS 39%"),
        ] {
            let data = BipolarKnobData {
                position: Some(position),
                disabled: false,
                codes: codes.clone(),
                dot: false,
                label: None,
            };
            let mut node = AccessNode::new(Role::Slider);
            knob.describe(&data, &mut node);
            assert_eq!(node.numeric_value(), Some(numeric));
            assert_eq!(node.value(), Some(value));
            assert!(!node.is_disabled());
        }
    }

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
                    TabLarge::new(TabSide::Top, skin),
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

/// The half of the painter contract only a host that keeps its widgets needs.
///
/// A host that rebuilds its tree on every message learns a new value by
/// being rebuilt. A retained host cannot rebuild for that. Rebuilding would
/// throw away the gesture the hand is in the middle of. It would also throw
/// away the pointer capture feeding it, and the run of clicks a double click
/// is made of. So it tells the mounted control instead, through here.
pub(crate) trait Retained: ControlPainter {
    fn describe(&self, _data: &Self::Data, _node: &mut AccessNode) {}

    /// Puts what the endpoint now ctx into the data this painter draws, and
    /// says whether that changed the picture.
    fn set_read(_data: &mut Self::Data, _value: &ReadValue<'_>) -> bool {
        false
    }
}

impl Retained for Illustrated {}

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

impl Retained for Fader {}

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
    fn describe(&self, data: &Self::Data, node: &mut AccessNode) {
        const PERCENT: f64 = 100.0;

        let Some(value) = data.value else {
            return;
        };
        node.set_role(Role::Slider);
        if let Some(label) = &data.label {
            node.set_label(label.as_str());
        }
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(PERCENT);
        node.set_numeric_value((f64::from(value) * PERCENT).round());
        if data.disabled {
            node.set_disabled();
        }
    }
}

impl Retained for BipolarKnob {
    fn describe(&self, data: &Self::Data, node: &mut AccessNode) {
        const PERCENT: f64 = 100.0;

        node.set_role(Role::Slider);
        if let Some(label) = &data.label {
            node.set_label(label.as_str());
        }
        node.set_min_numeric_value(-PERCENT);
        node.set_max_numeric_value(PERCENT);
        if let Some(position) = data.position {
            node.set_numeric_value((f64::from(position) * PERCENT).round());
        }
        if let Some(words) = self.words(data) {
            node.set_value(words);
        }
        if data.disabled {
            node.set_disabled();
        }
    }
}

fn describe_route(data: &RouteData, node: &mut AccessNode) {
    const PERCENT: f64 = 100.0;

    node.set_role(Role::Slider);
    node.set_min_numeric_value(0.0);
    node.set_max_numeric_value(PERCENT);
    if let Some(amount) = data.amount {
        node.set_numeric_value((f64::from(amount) * PERCENT).round());
    }
    if let (Some(code), Some(amount)) = (data.code(), data.percent()) {
        node.set_value(format!("{code} {amount}%"));
    }
    if data.disabled {
        node.set_disabled();
    }
}

impl Retained for DualRingKnob {
    fn describe(&self, data: &Self::Data, node: &mut AccessNode) {
        describe_route(data, node);
    }
}

impl Retained for RouteBar {
    fn describe(&self, data: &Self::Data, node: &mut AccessNode) {
        describe_route(data, node);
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
    fn describe(&self, data: &Self::Data, node: &mut AccessNode) {
        node.set_role(Role::Tab);
        node.set_label(data.label.as_str());
        node.set_selected(data.active);
    }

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

pub(crate) fn set_bool(data: &mut bool, value: &ReadValue<'_>) -> bool {
    let ReadValue::Bool(active) = value else {
        return false;
    };
    std::mem::replace(data, *active) != *active
}

pub(crate) fn set_scalar(data: &mut f32, value: &ReadValue<'_>) -> bool {
    let ReadValue::Scalar(value) = value else {
        return false;
    };
    let value = AsPrimitive::<f32>::as_(value.clamp(0.0, 1.0));
    std::mem::replace(data, value) != value
}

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

impl Retained for Context {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Text(breadcrumb) = value else {
            return false;
        };
        std::mem::replace(&mut data.breadcrumb, (*breadcrumb).to_owned()) != data.breadcrumb
    }
}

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

impl Retained for Telemetry {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Scalar(value) = value else {
            return false;
        };
        std::mem::replace(data, *value) != *value
    }
}

impl Retained for Clock {
    fn set_read(data: &mut Self::Data, value: &ReadValue<'_>) -> bool {
        let ReadValue::Scalar(position) = value else {
            return false;
        };
        std::mem::replace(&mut data.position, *position) != *position
    }
}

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
