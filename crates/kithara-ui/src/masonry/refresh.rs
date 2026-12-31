use kithara_platform::sync::Arc;

use crate::{
    atoms::{
        bar::preset::PresetData,
        deck::summary::Loaded,
        deck_tag::DeckTagData,
        design::{
            crossfader::Drawn as CrossfaderDrawn, select::SelectData, status_dot::StatusDotData,
        },
        icon::glyph::GlyphData,
        knob::{BipolarKnobData, KnobData},
        painter::ControlPainter,
        route::{RouteData, mode_of},
        wave::face::Drawn,
    },
    expand::Binding,
    hosts::controls::{Draws, Reading},
    masonry::retained::{
        MasonryHost, MasonryNode,
        mount::{Cx, NodeControl, painted, refreshing},
    },
    mount::{
        Preset,
        badge::{deck_tag::host::DeckTag, status_dot::host::StatusDot},
        deck::{
            summary::host::{Summary, snapshot},
            wave::host::Wave,
        },
        label::{glyph::host::Glyph, select::host::Select},
        panel::{lottie::host::Lottie, sprite::host::Sprite},
        scalar::{
            bipolar_knob::host::{BipolarKnob, position},
            crossfader::host::{Crossfader, Side},
            knob::host::{Knob, sample},
            route::host::{DualRingKnob, Route, RouteBar, amount},
        },
    },
    render::{ArtFrame, ReadValue, document::Ctx},
};

pub(crate) type DataRefresh<Data> = Box<dyn Fn(&mut Data, Ctx<'_, '_>) -> bool>;

pub(crate) fn illustrated(path: String) -> DataRefresh<ArtFrame> {
    Box::new(move |data, ctx| {
        let next = data
            .occurrence
            .map_or_else(|| ctx.control_art(&path), |index| ctx.art_at(&path, index));
        next.is_some_and(|frame| replace_if_changed(data, frame))
    })
}

/// The half of a drawn control only a host that keeps its widgets needs.
///
/// An immediate host asks the document again every frame and never holds a
/// leaf across two. Retained hosts mount leaves once. Controls with extra
/// state define here how to refresh from their source endpoint.
pub(crate) trait Refresh: Draws {
    /// How a leaf that is mounted once steps itself afterwards, given the
    /// binding its reading came from.
    ///
    /// Passed separately instead of stored on the reading because only retained
    /// hosts need it. Immediate hosts re-read the document every frame.
    fn refresh(
        &self,
        read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<<Self::Painter as ControlPainter>::Data>>;
}

impl Refresh for Wave<'_> {
    fn refresh(&self, read: Reading<'_>, _binding: Option<&Binding>) -> Option<DataRefresh<Drawn>> {
        let scope = read.scope.to_owned();
        let zoom = self
            .zoom
            .map(|binding| read.ctx.ui.resolve(binding.key).to_owned());
        Some(Box::new(move |data, ctx| {
            data.refresh(&ctx, &scope, zoom.as_deref())
        }))
    }
}

macro_rules! refreshing_control {
    ($ty:ty) => {
        impl NodeControl for $ty {
            fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
            where
                A: std::fmt::Debug + Send + 'static,
            {
                refreshing(self, host, cx)
            }
        }
    };
}

refreshing_control!(Wave<'_>);

impl Refresh for Select<'_> {
    fn refresh(
        &self,
        read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<SelectData>> {
        let binding = binding?.clone();
        let default_label = self.default_label(read.ctx.ui).to_owned();
        Some(Box::new(move |data, ctx| {
            let value = ctx.read(&binding);
            let label = match value {
                Some(ReadValue::Text(label)) => label,
                _ => &default_label,
            };
            if data.label == label {
                return false;
            }
            data.label = label.to_owned();
            true
        }))
    }
}

refreshing_control!(Select<'_>);

impl Refresh for Preset {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<PresetData>> {
        Some(Box::new(refresh))
    }
}

refreshing_control!(Preset);

fn refresh(data: &mut PresetData, ctx: Ctx<'_, '_>) -> bool {
    let active = Preset::active(data.items, ctx);
    replace_if_changed(&mut data.active, active)
}

fn replace_if_changed<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if next == *slot {
        return false;
    }
    *slot = next;
    true
}

impl Refresh for Summary {
    fn refresh(
        &self,
        read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<Loaded>> {
        let scope = read.scope.to_owned();
        Some(Box::new(move |data, ctx| {
            replace_if_changed(data, snapshot(None, &ctx, &scope))
        }))
    }
}

refreshing_control!(Summary);

mod lottie {
    use super::{Binding, DataRefresh, Reading, Refresh, replace_if_changed};
    use crate::{
        atoms::picture::lottie::Standing,
        mount::panel::{
            lottie::host::{Lottie, flagged, standing},
            motion::seconds,
        },
    };

    impl Refresh for Lottie<'_> {
        /// Retained hosts mount a leaf once and refresh only on change. Artwork
        /// advances by re-reading its endpoint rather than remounting.
        fn refresh(
            &self,
            read: Reading<'_>,
            binding: Option<&Binding>,
        ) -> Option<DataRefresh<Standing>> {
            let artwork = read
                .skin
                .artwork(read.ctx.ui.resolve(self.artwork))
                .cloned();
            let active_artwork = self
                .active_artwork
                .and_then(|name| read.skin.artwork(read.ctx.ui.resolve(name)).cloned());
            let flag = read.ctx.endpoint(self.active).map(ToOwned::to_owned);
            let endpoint = read.ctx.endpoint(binding)?.to_owned();
            let pass = self.seconds;
            Some(Box::new(move |data, ctx| {
                let showing = active_artwork
                    .as_ref()
                    .filter(|_| flag.as_deref().is_some_and(|flag| flagged(ctx.get(flag))))
                    .cloned()
                    .or_else(|| artwork.clone());
                replace_if_changed(
                    data,
                    standing(showing, pass, seconds(ctx.get(&endpoint).as_ref())),
                )
            }))
        }
    }
}

mod sprite {
    use super::{Binding, DataRefresh, Reading, Refresh, replace_if_changed};
    use crate::{
        draw::Image,
        mount::panel::{
            motion::seconds,
            sprite::host::{Sprite, frame},
        },
    };

    impl Refresh for Sprite {
        /// Retained hosts mount a leaf once and refresh only on change. Sheets
        /// advance by re-reading their endpoint rather than remounting.
        fn refresh(
            &self,
            read: Reading<'_>,
            binding: Option<&Binding>,
        ) -> Option<DataRefresh<Option<Image>>> {
            let sheet = read.skin.sheet(read.ctx.ui.resolve(self.sheet)).cloned();
            let endpoint = read.ctx.endpoint(binding)?.to_owned();
            let pass = self.seconds;
            Some(Box::new(move |data, ctx| {
                let next = frame(sheet.as_ref(), pass, seconds(ctx.get(&endpoint).as_ref()));
                if next.as_ref().map(Image::id) == data.as_ref().map(Image::id) {
                    return false;
                }
                replace_if_changed(data, next)
            }))
        }
    }
}

refreshing_control!(Lottie<'_>);
refreshing_control!(Sprite);

impl Refresh for Glyph<'_> {
    fn refresh(
        &self,
        read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<GlyphData>> {
        let appearance = self.appearance(read.skin)?;
        let palette = Arc::clone(&read.skin.palette);
        let color = self.color.cloned();
        let active = self.active.cloned();
        Some(Box::new(move |data, ctx| {
            let next = appearance.data(
                ctx.flag(active.as_ref()),
                ctx.color_role(color.as_ref()),
                &palette,
            );
            replace_if_changed(data, next)
        }))
    }
}

impl NodeControl for Glyph<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        if self.active.is_some() || self.color.and_then(|color| color.binding()).is_some() {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}

impl Refresh for StatusDot<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<StatusDotData>> {
        let active = self.active?.clone();
        Some(Box::new(move |data, ctx| {
            replace_if_changed(&mut data.active, ctx.flag(Some(&active)))
        }))
    }
}

refreshing_control!(StatusDot<'_>);

impl Refresh for DeckTag<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<DeckTagData>> {
        let master = self.master.cloned();
        let active = self.active.cloned();
        Some(Box::new(move |data, ctx| {
            let next = DeckTagData {
                master: ctx.flag(master.as_ref()),
                active: active
                    .as_ref()
                    .is_none_or(|binding| ctx.flag(Some(binding))),
            };
            std::mem::replace(data, next) != *data
        }))
    }
}

impl NodeControl for DeckTag<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        if self.master.is_some() || self.active.is_some() {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}

impl Refresh for Knob<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<KnobData>> {
        let disabled = self.disabled.cloned();
        let binding = binding?.clone();
        Some(Box::new(move |data, ctx| {
            replace_if_changed(&mut data.disabled, ctx.flag(disabled.as_ref()))
                | replace_if_changed(&mut data.value, sample(ctx.read(&binding).as_ref()))
        }))
    }
}

refreshing_control!(Knob<'_>);

impl Refresh for BipolarKnob<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<BipolarKnobData>> {
        let disabled = self.disabled.cloned();
        let binding = binding?.clone();
        Some(Box::new(move |data, ctx| {
            replace_if_changed(&mut data.disabled, ctx.flag(disabled.as_ref()))
                | replace_if_changed(&mut data.position, position(ctx.read(&binding).as_ref()))
        }))
    }
}

refreshing_control!(BipolarKnob<'_>);

impl Route<'_> {
    fn refresh(&self, binding: &Binding) -> DataRefresh<RouteData> {
        let binding = binding.clone();
        let disabled = self.disabled.cloned();
        let mode = self.mode.clone();
        Box::new(move |data, ctx| {
            let next = mode_of(ctx.read(&mode).as_ref(), data.items.len());
            replace_if_changed(&mut data.mode, next)
                | replace_if_changed(&mut data.amount, amount(ctx.read(&binding).as_ref()))
                | replace_if_changed(&mut data.disabled, ctx.flag(disabled.as_ref()))
        })
    }
}

impl Refresh for DualRingKnob<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<RouteData>> {
        Some(self.route.refresh(binding?))
    }
}

refreshing_control!(DualRingKnob<'_>);

impl Refresh for RouteBar<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        binding: Option<&Binding>,
    ) -> Option<DataRefresh<RouteData>> {
        Some(self.route.refresh(binding?))
    }
}

refreshing_control!(RouteBar<'_>);

impl Refresh for Crossfader<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _binding: Option<&Binding>,
    ) -> Option<DataRefresh<CrossfaderDrawn>> {
        let left = self
            .left
            .as_ref()
            .map(|side| (side.master.cloned(), side.active.cloned()));
        let right = self
            .right
            .as_ref()
            .map(|side| (side.master.cloned(), side.active.cloned()));
        Some(Box::new(move |data, ctx| {
            let tag = |flags: &Option<(Option<Binding>, Option<Binding>)>| {
                flags.as_ref().map(|(master, active)| DeckTagData {
                    master: ctx.flag(master.as_ref()),
                    active: active
                        .as_ref()
                        .is_none_or(|binding| ctx.flag(Some(binding))),
                })
            };
            let next = CrossfaderDrawn {
                value: data.value,
                left: tag(&left),
                right: tag(&right),
            };
            std::mem::replace(data, next) != *data
        }))
    }
}

impl NodeControl for Crossfader<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let bound = |side: &Option<Side<'_>>| {
            side.as_ref()
                .is_some_and(|side| side.master.is_some() || side.active.is_some())
        };
        if bound(&self.left) || bound(&self.right) {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}

#[cfg(test)]
mod select_tests {
    use std::cell::Cell;

    use kithara_test_utils::kithara;

    use super::{Refresh, Select};
    use crate::{
        atoms::painter::ControlPainter,
        builtin,
        compile::{CompiledNode, compile},
        draw::{DrawBuffers, DrawCmd, Rect},
        expand::{ControlSpec, ExpandedNode},
        hosts::controls::{Draws, Reading},
        masonry::retained::{Painted, controls::MasonryControl},
        registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
        render::{Clock, Ctx, ReadValue, Reads},
        shaping::TextContext,
        source::{MemResolver, UiConfig},
        view,
    };

    struct Value(Cell<Option<&'static str>>);

    impl Reads for Value {
        fn get(&self, _: &str) -> Option<ReadValue<'_>> {
            self.0.get().map(ReadValue::Text)
        }
    }

    #[kithara::test]
    fn select_text_and_measure_follow_present_missing_present_reads_on_both_hosts() {
        for (fields, fallback) in [
            (
                r#"label: "Choose an audio output device", options: ["A", "USB"]"#,
                "Choose an audio output device",
            ),
            (r#"options: ["Scarlett 4i4 USB", "A"]"#, "Scarlett 4i4 USB"),
            (
                r#"label: "Choose an audio output device""#,
                "Choose an audio output device",
            ),
            ("", ""),
        ] {
            let mut resolver = MemResolver::default();
            resolver.insert(
                "select.klayout.ron",
                r#"(schema: "kithara.layout", version: 1,
                id: "select", root: Module(instance: "row", source: "select.kmodule.ron"))"#,
            );
            resolver.insert(
                "select.kmodule.ron",
                &format!(
                    r#"(schema: "kithara.module",
                version: 1, id: "select", root: Select(id: "picker", read: Model(id: "value"), {fields}))"#
                ),
            );
            let mut endpoints = MapEndpoints::default();
            endpoints.insert(
                EndpointCategory::Model,
                "value",
                EndpointDesc::new(ValueKind::Text),
            );
            let ui = compile(
                "select.klayout.ron",
                &resolver,
                &endpoints,
                builtin::skin_doc(),
                builtin::text_doc(),
                &UiConfig::default(),
                &view::EMPTY,
            )
            .unwrap_or_else(|error| panic!("select must compile: {error}"));
            let CompiledNode::Module { root, .. } = &ui.root else {
                panic!("expected a module");
            };
            let ExpandedNode::Control {
                spec: ControlSpec::Select { label, options },
                read: Some(binding),
                ..
            } = root.as_ref()
            else {
                panic!("expected a select");
            };
            let skin = builtin::skin();
            let state = Value(Cell::new(Some("A")));
            let ctx = || Ctx::new(&ui, &state, &view::EMPTY, skin.document(), Clock::default());
            let control = Select::builder().label(*label).options(options).build();
            let initial = ReadValue::Text("A");
            let reading = Reading {
                skin,
                scope: "",
                ctx: ctx(),
                value: Some(&initial),
            };
            let data = control.data(reading).expect("select has data");
            let refresh = control
                .refresh(reading, Some(binding))
                .expect("bound select refreshes");
            let painter = control.painter(skin);
            let mut retained =
                Painted::pooled(painter.clone(), data, skin, &DrawBuffers::default())
                    .refreshing(refresh);
            let mut text = TextContext::from(skin.text_resources.as_ref());
            for next in [Some("A"), None, Some("USB")] {
                state.0.set(next);
                retained.refresh(ctx());
                let value = state.get("value");
                let immediate = control
                    .data(Reading {
                        value: value.as_ref(),
                        ..reading
                    })
                    .expect("select has data");
                let expected = next.unwrap_or(fallback);
                assert_eq!(immediate.label, expected);
                let size = painter.measure(&mut text, &immediate);
                assert_eq!(retained.measure(), size);
                let list = retained.draw_list(Rect {
                    x: 0.0,
                    y: 0.0,
                    w: size.width,
                    h: 26.0,
                });
                assert!(
                    list.commands().iter().any(|command| matches!(command,
                    DrawCmd::Text { content, .. } if content == expected)),
                    "retained select must paint {expected:?}"
                );
            }
        }
    }
}
