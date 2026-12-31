use std::rc::Rc;

use masonry::accesskit::Node as AccessNode;

use crate::{
    draw::{DrawBuffers, DrawList, DrawListBuilder, Rect},
    hosts::{
        controls::{Grip, IndexEvent, IndexPress, Indexing, Press, Span},
        event::{control_event, span_event},
    },
    interact::{
        CursorShape, Hit, Hover, Input, Outcome, PointerOwnership, PointerPhase,
        recognizers::{Edge, Span as SpanRecognizer, SpanState, click},
    },
    masonry::{
        refresh::DataRefresh,
        retained::{
            controls::{MasonryControl, Retained},
            custom::{HostAction, Repaint},
        },
    },
    render::{ControlAction, Published, ReadValue, ScalarRange, Skin, document::Ctx},
    shaping::TextContext,
};

pub(crate) struct Painted<Painter>
where
    Painter: Retained,
{
    data: Painter::Data,
    index: IndexPress,
    interaction: Option<Interaction<Painter::Data>>,
    pools: Option<DrawBuffers>,
    refresh: Option<DataRefresh<Painter::Data>>,
    painter: Painter,
    press: Press,
    text: TextContext,
    repaint: bool,
}

struct Interaction<Data> {
    map_event: Rc<dyn Fn(Published) -> HostAction>,
    recognize: Recognize<Data>,
    path: String,
}

enum Recognize<Data> {
    Press,
    Index {
        count: usize,
        map: Option<IndexEvent<Data>>,
    },
    Span(Box<Spanned>),
}

/// An interval drag in flight. The press picks a handle against the
/// recognizer's interval. New intervals rebuild the recognizer while gesture
/// state survives application updates.
struct Spanned {
    spec: Span,
    recognizer: SpanRecognizer,
    state: SpanState,
}

impl Spanned {
    fn new(spec: Span) -> Self {
        Self {
            recognizer: spec.recognizer(),
            spec,
            state: SpanState::default(),
        }
    }

    fn at(&mut self, value: ScalarRange) {
        self.spec = self.spec.at(value);
        self.recognizer = self.spec.recognizer();
    }

    fn follow(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<(Edge, f32)> {
        let had_pointer = self.state.captures_pointer();
        let outcome = self.recognizer.on_input(&mut self.state, input, hit);
        cancel_gesture_pointer(input, || self.state.cancel_pointer());
        outcome.with_ownership(pointer_transfer(had_pointer, self.state.captures_pointer()))
    }
}

fn cancel_gesture_pointer(input: Input<'_>, cancel: impl FnOnce()) {
    if matches!(
        input,
        Input::Pointer(pointer)
            if matches!(pointer.phase, PointerPhase::Cancel | PointerPhase::DoubleClick)
    ) {
        cancel();
    }
}

const fn pointer_transfer(had_pointer: bool, has_pointer: bool) -> PointerOwnership {
    match (had_pointer, has_pointer) {
        (false, true) => PointerOwnership::Claim,
        (true, false) => PointerOwnership::Release,
        _ => PointerOwnership::Unchanged,
    }
}

impl<Painter> Painted<Painter>
where
    Painter: Retained,
{
    fn gripped(&self, hit: &Hit) -> Hit {
        self.painter.gripped(&self.data, *hit)
    }

    pub(crate) fn interactive(
        mut self,
        grip: Grip,
        path: String,
        map_event: Rc<dyn Fn(Published) -> HostAction>,
        index_event: Option<IndexEvent<Painter::Data>>,
    ) -> Self {
        let recognize = match grip {
            Grip::None | Grip::Drag(_) => return self,
            Grip::Press => Recognize::Press,
            Grip::Index { count } => Recognize::Index {
                count,
                map: index_event,
            },
            Grip::Span(span) => Recognize::Span(Box::new(Spanned::new(span))),
        };
        self.interaction = Some(Interaction {
            map_event,
            recognize,
            path,
        });
        self
    }

    fn moved_to(&mut self, value: &ReadValue<'_>) {
        let Some(interaction) = &mut self.interaction else {
            return;
        };
        if let (Recognize::Span(span), ReadValue::Range(value)) =
            (&mut interaction.recognize, value)
        {
            span.at(*value);
        }
    }

    pub(crate) fn pooled(
        painter: Painter,
        data: Painter::Data,
        skin: &Skin,
        pools: &DrawBuffers,
    ) -> Self {
        Self {
            data,
            painter,
            interaction: None,
            index: IndexPress::default(),
            pools: Some(pools.clone()),
            press: Press::default(),
            refresh: None,
            repaint: false,
            text: TextContext::from(skin.text_resources.as_ref()),
        }
    }

    pub(crate) fn refreshing(mut self, refresh: DataRefresh<Painter::Data>) -> Self {
        self.refresh = Some(refresh);
        self
    }
}

impl<Painter: Retained + 'static> MasonryControl for Painted<Painter> {
    fn accepts_input(&self) -> bool {
        self.interaction.is_some() && self.artwork().is_none_or(|frame| !frame.disabled)
    }

    fn hit_test(&self, hit: Hit) -> bool {
        self.gripped(&hit).over()
    }

    fn artwork(&self) -> Option<&crate::render::ArtFrame> {
        Painter::artwork(&self.data)
    }

    fn clear_focus(&mut self) {
        self.press.clear_focus();
    }

    fn accessible_value(&self) -> Option<&str> {
        Painter::accessible_value(&self.data)
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        self.interaction
            .as_ref()
            .map_or(CursorShape::None, |interaction| {
                match &interaction.recognize {
                    Recognize::Press => {
                        Hover::new(CursorShape::Pointer).cursor(self.press.is_pressed(), hit)
                    }
                    Recognize::Index { count, .. } => self
                        .painter
                        .index_at(&self.data, hit, *count)
                        .map_or(CursorShape::None, |_| CursorShape::Pointer),
                    Recognize::Span(span) => {
                        span.recognizer.cursor(&span.state, &self.gripped(hit))
                    }
                }
            })
    }

    fn describe(&self, node: &mut AccessNode) {
        self.painter.describe(&self.data, node);
    }

    fn draw_list(&mut self, bounds: Rect) -> DrawList {
        self.draw_list_at(bounds, 1.0)
    }

    fn draw_list_at(&mut self, bounds: Rect, scale: f32) -> DrawList {
        self.repaint = false;
        let mut list = self
            .pools
            .as_ref()
            .map_or_else(DrawListBuilder::default, DrawBuffers::list);
        let indexed = matches!(
            self.interaction
                .as_ref()
                .map(|interaction| &interaction.recognize),
            Some(Recognize::Index { .. })
        );
        if indexed {
            self.painter.draw_indexed(
                &mut list,
                &mut self.text,
                &self.data,
                bounds,
                self.press
                    .indexed_visual(&self.index, Painter::artwork(&self.data)),
            );
        } else {
            self.painter.draw_at_scale(
                &mut list,
                &mut self.text,
                &self.data,
                bounds,
                self.painter.visual(self.press.visual()),
                scale,
            );
        }
        list.finish()
    }

    fn focused_item(&self) -> Option<usize> {
        self.press.focused(self.artwork()?)
    }

    fn hover(&mut self, hovered: bool) -> bool {
        if !Painter::READS_POINTER {
            return false;
        }
        self.repaint |= match self
            .interaction
            .as_ref()
            .map(|interaction| &interaction.recognize)
        {
            Some(Recognize::Index { .. }) => self.index.hover(hovered),
            _ => self.press.hover(hovered),
        };
        self.repaint
    }

    fn inherit(&mut self, old: &mut dyn std::any::Any) -> bool {
        let Some(old) = old.downcast_mut::<Self>() else {
            return false;
        };
        let (Some(a), Some(b)) = (&mut self.interaction, &mut old.interaction) else {
            return false;
        };
        if a.path != b.path || Painter::artwork(&self.data).is_some_and(|f| f.disabled) {
            return false;
        }
        match (&mut a.recognize, &mut b.recognize) {
            (Recognize::Press, Recognize::Press) => {}
            (Recognize::Index { count: x, .. }, Recognize::Index { count: y, .. }) if x == y => {}
            (Recognize::Span(x), Recognize::Span(y)) => std::mem::swap(&mut x.state, &mut y.state),
            _ => return false,
        }
        self.press = std::mem::take(&mut old.press);
        self.index = std::mem::take(&mut old.index);
        true
    }

    /// Applies the interaction's value immediately so the control draws
    /// its own edit. The host's snapped answer arrives one frame later.
    fn input(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<HostAction> {
        let indexed =
            self.interaction
                .as_ref()
                .and_then(|interaction| match &interaction.recognize {
                    Recognize::Index { count, .. } => {
                        Some((*count, self.painter.index_at(&self.data, hit, *count)))
                    }
                    _ => None,
                });
        if Painter::READS_POINTER && indexed.is_none() {
            self.repaint |= self.press.press(input, hit);
        }
        let gripped = self.gripped(hit);
        let Some(interaction) = &mut self.interaction else {
            return Outcome::IGNORED;
        };
        if let Some(frame) = Painter::artwork(&self.data)
            && let Some(result) = self.press.artwork(frame, &mut self.index, input, hit, true)
        {
            return result
                .map(|action| (interaction.map_event)(control_event(&interaction.path, action)));
        }
        match &mut interaction.recognize {
            Recognize::Press => click::on_input(input, hit).map(|()| {
                (interaction.map_event)(control_event(&interaction.path, ControlAction::Activate))
            }),
            Recognize::Index { map, .. } => {
                let index = indexed.and_then(|(_, index)| index);
                let (changed, outcome) = Indexing::new(&self.data, &interaction.path, *map)
                    .on_input(&mut self.index, input, index);
                self.repaint |= Painter::READS_POINTER && changed;
                outcome.map(|event| (interaction.map_event)(event))
            }
            Recognize::Span(span) => {
                let outcome = span.follow(input, &gripped);
                if let Some((edge, value)) = outcome.value() {
                    let next = span.spec.moved(edge, value);
                    span.at(next);
                    self.repaint |= Painter::set_read(&mut self.data, &ReadValue::Range(next));
                }
                outcome.map(|(edge, value)| {
                    (interaction.map_event)(span_event(&interaction.path, edge, value))
                })
            }
        }
    }

    fn measure(&mut self) -> crate::hosts::solve::Size {
        self.painter.measure(&mut self.text, &self.data)
    }

    fn reads_pointer(&self) -> bool {
        Painter::READS_POINTER
    }

    fn refresh(&mut self, ctx: Ctx<'_, '_>) -> bool {
        let Some(refresh) = self.refresh.as_ref() else {
            return false;
        };
        self.repaint |= refresh(&mut self.data, ctx);
        self.repaint
    }

    fn repaint(&self) -> Repaint {
        if self.repaint {
            Repaint::NextFrame
        } else {
            Repaint::None
        }
    }

    fn set_read(&mut self, value: &ReadValue<'_>) -> bool {
        self.repaint |= Painter::set_read(&mut self.data, value);
        self.moved_to(value);
        self.repaint
    }
}

#[cfg(test)]
mod indexed {
    use std::rc::Rc;

    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{
            bar::preset::{Preset, PresetData},
            design::segmented::{Segmented, SegmentedData},
        },
        builtin,
        draw::Pt,
        hosts::controls::Draws,
        interact::{PointerOwnership, PointerPhase, Propagation, mouse},
        mount,
        render::{Reads, document::probe},
    };

    #[derive(Clone, Copy)]
    struct Points {
        first: Pt,
        gap: Pt,
        second: Pt,
        x_padding: Pt,
        y_padding: Pt,
    }

    fn bounds() -> Rect {
        Rect {
            h: 42.0,
            w: 126.0,
            x: 0.0,
            y: 0.0,
        }
    }

    fn preset_data() -> PresetData {
        struct NoReads;

        impl Reads for NoReads {
            fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
                None
            }
        }

        mount::Preset::snapshot(probe(&NoReads))
    }

    fn skin() -> Skin {
        let mut skin = builtin::skin().clone();
        skin.global_bar.selector_padding_y = 4.0;
        skin
    }

    fn points(skin: &Skin) -> Points {
        let metrics = skin.global_bar;
        let selector_x = metrics.selector_padding_x;
        let selector_y = metrics.selector_padding_y;
        let selector_width = bounds().w - selector_x * 2.0;
        let chip_width = (selector_width - metrics.chip_gap) / 2.0;
        let y = selector_y + (bounds().h - selector_y * 2.0) / 2.0;
        Points {
            first: Pt {
                y,
                x: selector_x + chip_width / 2.0,
            },
            gap: Pt {
                y,
                x: selector_x + chip_width + metrics.chip_gap / 2.0,
            },
            second: Pt {
                y,
                x: selector_x + chip_width + metrics.chip_gap + chip_width / 2.0,
            },
            x_padding: Pt {
                y,
                x: selector_x / 2.0,
            },
            y_padding: Pt {
                x: selector_x + chip_width / 2.0,
                y: selector_y / 2.0,
            },
        }
    }

    fn preset(skin: &Skin, map: Option<IndexEvent<PresetData>>) -> Painted<Preset> {
        Painted::pooled(
            Preset::new(skin),
            preset_data(),
            skin,
            &DrawBuffers::default(),
        )
        .interactive(
            Grip::Index { count: 2 },
            "bar/presets".to_owned(),
            Rc::new(HostAction::new),
            map,
        )
    }

    fn answer<Painter>(
        control: &mut Painted<Painter>,
        phase: PointerPhase,
        point: Option<Pt>,
    ) -> (Option<Published>, Propagation, PointerOwnership)
    where
        Painter: Retained + 'static,
    {
        let outcome = control.input(
            Input::Pointer(mouse(phase, point)),
            &Hit::new(point, bounds()),
        );
        let propagation = outcome.propagation();
        let ownership = outcome.ownership();
        let event = outcome
            .value()
            .and_then(|action| action.downcast::<Published>().ok());
        (event, propagation, ownership)
    }

    #[kithara::test]
    fn an_ordinary_retained_index_keeps_its_path_addressed_select_index() {
        let skin = builtin::skin();
        let mut control = Painted::pooled(
            Segmented::new(skin),
            SegmentedData {
                active: None,
                items: vec!["A".to_owned(), "B".to_owned()],
            },
            skin,
            &DrawBuffers::default(),
        )
        .interactive(
            Grip::Index { count: 2 },
            "gallery/segments".to_owned(),
            Rc::new(HostAction::new),
            None,
        );

        assert_eq!(
            answer(
                &mut control,
                PointerPhase::Down,
                Some(Pt { x: 94.0, y: 21.0 }),
            ),
            (
                Some(Published::Gesture {
                    path: "gallery/segments".to_owned(),
                    action: ControlAction::SelectIndex(1),
                }),
                Propagation::Captured,
                PointerOwnership::Unchanged,
            )
        );
    }

    #[kithara::test]
    fn retained_preset_mapper_arms_on_down_and_publishes_only_on_same_chip_up() {
        let map = mount::Preset.index_event();
        let skin = skin();
        let points = points(&skin);

        for (point, expected) in [
            (points.first, builtin::MICRO_PRESET),
            (points.second, builtin::PLAYER_PRESET),
        ] {
            let mut control = preset(&skin, map);
            assert_eq!(
                answer(&mut control, PointerPhase::Down, Some(point)),
                (None, Propagation::Captured, PointerOwnership::Claim,)
            );
            assert_eq!(
                answer(&mut control, PointerPhase::Up, Some(point)),
                (
                    Some(Published::Gesture {
                        path: "bar/presets".to_owned(),
                        action: ControlAction::Text(expected.to_owned()),
                    }),
                    Propagation::Captured,
                    PointerOwnership::Release,
                )
            );
        }
    }

    #[kithara::test]
    fn retained_preset_mapper_cancels_on_another_chip_cancel_or_leave() {
        let map = mount::Preset.index_event();
        let skin = skin();
        let points = points(&skin);
        let mut control = preset(&skin, map);

        let _ = answer(&mut control, PointerPhase::Down, Some(points.first));
        let _ = answer(&mut control, PointerPhase::Move, Some(points.second));
        assert_eq!(control.index.visual().pressed_origin, Some(0));
        assert_eq!(control.index.visual().hovered, Some(1));
        assert_eq!(
            answer(&mut control, PointerPhase::Up, Some(points.second)),
            (None, Propagation::Captured, PointerOwnership::Release,)
        );

        for (phase, propagation) in [
            (PointerPhase::Cancel, Propagation::Ignored),
            (PointerPhase::Leave, Propagation::Captured),
        ] {
            let _ = answer(&mut control, PointerPhase::Down, Some(points.first));
            assert_eq!(
                answer(&mut control, phase, None),
                (None, propagation, PointerOwnership::Release)
            );
            assert_eq!(control.index.visual().pressed_origin, None);
        }
    }

    #[kithara::test]
    fn retained_preset_padding_and_the_outside_are_not_interactive() {
        let skin = skin();
        let mut control = preset(&skin, mount::Preset.index_event());
        let points = points(&skin);
        for point in [points.first, points.second] {
            assert_eq!(
                control.cursor(&Hit::new(Some(point), bounds())),
                CursorShape::Pointer
            );
        }

        for point in [
            points.x_padding,
            points.y_padding,
            Pt {
                x: -1.0,
                y: points.first.y,
            },
        ] {
            let hit = Hit::new(Some(point), bounds());
            assert_eq!(control.cursor(&hit), CursorShape::None);
            assert_eq!(
                answer(&mut control, PointerPhase::Move, Some(point)),
                (None, Propagation::Ignored, PointerOwnership::Unchanged,)
            );
            assert_eq!(control.index.visual().hovered, None);
            assert_eq!(
                answer(&mut control, PointerPhase::Down, Some(point)),
                (None, Propagation::Ignored, PointerOwnership::Unchanged,)
            );
            assert_eq!(control.index.visual().pressed_origin, None);
            assert_eq!(
                answer(&mut control, PointerPhase::Up, Some(point)),
                (None, Propagation::Ignored, PointerOwnership::Unchanged,)
            );

            let _ = answer(&mut control, PointerPhase::Down, Some(points.first));
            let _ = answer(&mut control, PointerPhase::Move, Some(point));
            assert_eq!(control.index.visual().hovered, None);
            assert_eq!(
                answer(&mut control, PointerPhase::Up, Some(point)),
                (None, Propagation::Captured, PointerOwnership::Release,)
            );
        }
    }

    #[kithara::test]
    fn the_retained_seam_between_two_preset_chips_is_a_target() {
        let skin = skin();
        let control = preset(&skin, mount::Preset.index_event());
        let hit = Hit::new(Some(points(&skin).gap), bounds());

        assert_eq!(control.cursor(&hit), CursorShape::Pointer);
    }

    fn no_event(_data: &PresetData, _index: usize) -> Option<ControlAction> {
        None
    }

    fn bounded_segment_event(data: &SegmentedData, index: usize) -> Option<ControlAction> {
        data.items
            .get(index)
            .map(|_| ControlAction::Text(index.to_string()))
    }

    #[kithara::test]
    fn retained_invalid_and_out_of_range_mapper_results_publish_nothing() {
        let skin = skin();
        let points = points(&skin);
        let mut control = preset(&skin, Some(no_event));
        assert_eq!(
            answer(&mut control, PointerPhase::Down, Some(points.first)),
            (None, Propagation::Captured, PointerOwnership::Claim,)
        );
        assert_eq!(
            answer(&mut control, PointerPhase::Up, Some(points.first)),
            (None, Propagation::Captured, PointerOwnership::Release,)
        );

        let skin = builtin::skin();
        let mut out_of_range = Painted::pooled(
            Segmented::new(skin),
            SegmentedData {
                active: None,
                items: vec!["A".to_owned(), "B".to_owned()],
            },
            skin,
            &DrawBuffers::default(),
        )
        .interactive(
            Grip::Index { count: 3 },
            "gallery/segments".to_owned(),
            Rc::new(HostAction::new),
            Some(bounded_segment_event),
        );
        let third = Pt { x: 105.0, y: 21.0 };
        assert_eq!(
            answer(&mut out_of_range, PointerPhase::Down, Some(third)),
            (None, Propagation::Captured, PointerOwnership::Claim,)
        );
        assert_eq!(
            answer(&mut out_of_range, PointerPhase::Up, Some(third)),
            (None, Propagation::Captured, PointerOwnership::Release,)
        );
        assert_eq!(out_of_range.index.visual().pressed_origin, None);
    }
}
