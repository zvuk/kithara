use iced::{
    Alignment, Element, Length, Size,
    mouse::Interaction,
    widget,
    widget::{Space, Stack, container},
};

use super::{
    control::{Placed, render_control},
    geometry::{HostedLayout, Rendered, apply_box, apply_size, bordered, filled, hinted, padding},
    host,
    measure::{Flex, Measured},
};
use crate::{
    atoms::picture::illustrated::Illustrated,
    draw::Transform,
    engine::Presses,
    expand::{Binding, ControlSpec, ExpandedNode, header_path},
    hosts::{controls::declared_box, hosted::HostedControlPlan, solve, surface::entry_value},
    iced::{
        controls::{Gesture, Paint},
        hover::hover_filled,
        immediate::{
            Anchored, Modal, ModuleChrome, Placement, Viewport, WheelSurface, drop_outline,
        },
        layer::window_layers,
        placed::placed,
    },
    ids::InternId,
    layout::Axis,
    module::{MeasureAxis, TextAlign},
    render::{
        ArtFrame, ControlAction, InputOwner, Published, Reads, Skin,
        document::{
            About, Ctx, Group, GroupMount, Host as DocumentHost, Measured as MeasuredPlan,
            Modal as DocumentModal, Module as DocumentModule, PlacedMount,
            Popover as DocumentPopover, SplitMount, StageMount,
        },
    },
    size::{Dim, SizeSpec},
};

pub(super) struct IcedHost<'a, 'r> {
    skin: &'a Skin,
    ctx: Ctx<'a, 'r>,
}

impl<'a, 'r> IcedHost<'a, 'r> {
    fn activation(
        &self,
        path: InternId,
        plan: HostedControlPlan<()>,
        child: Element<'a, Published>,
        transform: Transform,
    ) -> Element<'a, Published> {
        let path = self.ctx.ui.resolve(path);
        let recording = self.ctx.presentation.and_then(|p| p.recording(path));
        let layout = HostedLayout::pressable(plan);
        let layout = match recording {
            Some(r) => HostedLayout::Layer(r, Box::new(layout)),
            None if transform.is_identity() => layout,
            None => HostedLayout::Transformed(transform, Box::new(layout)),
        };
        host::hosted(child, layout, self.skin.at(path))
    }

    pub(super) const fn new(ctx: Ctx<'a, 'r>, skin: &'a Skin) -> Self {
        Self { skin, ctx }
    }
}

impl<'a> DocumentHost for IcedHost<'a, '_> {
    type Output = Element<'a, Published>;

    fn composite(&mut self, id: InternId, count: usize) -> Option<(usize, Self::Output)> {
        let p = self.ctx.presentation?.stage(self.ctx.ui.resolve(id))?;
        Some((p.slot(count), crate::iced::layer::layer(&p, self.skin)))
    }

    fn control(
        &mut self,
        path: InternId,
        spec: &ControlSpec,
        read: Option<&Binding>,
        owner: InputOwner,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output {
        apply_box(
            self.ctx.ui.resolve(path),
            render_control(
                path,
                spec,
                read,
                self.ctx,
                self.skin,
                Placed {
                    owner,
                    transform,
                    stretch: size.is_some_and(|size| !matches!(size.w, Dim::Shrink)),
                },
            ),
            size.map(|size| declared_box(spec, Some(size), self.skin)),
        )
    }

    fn described(&mut self, output: Self::Output, about: About<'_>) -> Self::Output {
        let output = match about.hover() {
            Some(role) => hover_filled(output, self.skin.rgba(role).into()),
            None => output,
        };
        match about.hint() {
            Some(hint) => hinted(output, self.ctx.hint(Some(hint)), self.skin),
            None => output,
        }
    }

    fn group(&mut self, group: Group<'_>, children: Vec<GroupMount<Self::Output>>) -> Self::Output {
        let size = content_size(group.size());
        let mut flex = match group.axis() {
            Axis::Horizontal => Flex::row(children)
                .spacing(group.gap())
                .align(column_alignment(group.alignment()))
                .width(size.0)
                .height(size.1),
            Axis::Vertical => Flex::column(children)
                .spacing(group.gap())
                .align(column_alignment(group.alignment()))
                .width(size.0),
        }
        .measure(group.measure())
        .padding(padding(group.padding_x(), group.padding_y()));
        let lit = group.lit().filter(|lit| self.ctx.flag(Some(lit.flag())));
        if let Some(surface) = group.surface() {
            flex = flex.height(size.1);
            flex.wheel = Some(WheelSurface {
                path: self.ctx.ui.route(surface.path).to_owned(),
                entry: surface
                    .entry
                    .as_ref()
                    .map(|e| (entry_value(self.ctx, e), self.skin)),
            });
        }
        let element = bordered(
            filled(
                container(flex).width(size.0).height(size.1),
                lit.map_or_else(|| group.background(), |lit| lit.background()),
                group.background_alpha(),
                group.round(),
                self.skin,
            ),
            group.frame(),
            (
                lit.map_or_else(|| group.frame_color(), |lit| lit.frame_color()),
                group.frame_width(),
            ),
            size,
            self.skin,
        );
        let surface = if group.surface().is_some() {
            let bounds = Space::new().width(Length::Fill).height(Length::Fill);
            Stack::from_vec(vec![element, bounds.into()])
                .width(size.0)
                .height(size.1)
                .into()
        } else {
            element
        };
        apply_size(Rendered::leading(surface), group.size())
    }

    fn hit_region(
        &mut self,
        child: Self::Output,
        path: InternId,
        pose: Transform,
        region: Option<&crate::module::HitRegion>,
        decorative: bool,
        hosted: Option<&ExpandedNode>,
    ) -> Self::Output {
        if !decorative && region.is_none() {
            return child;
        }
        if let Some(p) = self.ctx.presentation
            && p.recording(self.ctx.ui.resolve(path)).is_some()
        {
            return Element::new(crate::iced::layer::Masked {
                child,
                presentation: p.clone(),
                pose,
                region: region.filter(|_| !decorative).cloned(),
            });
        }
        let mask = region.filter(|_| !decorative).cloned().map(Box::new);
        let layout = hosted.map(|node| Box::new(HostedLayout::new(node, self.ctx, self.skin)));
        host::hosted(child, HostedLayout::Mask(pose, mask, layout), self.skin)
    }

    fn hosted(
        &mut self,
        node: &ExpandedNode,
        child: Self::Output,
        pose: Transform,
    ) -> Self::Output {
        if pose.is_identity() {
            return host::host(child, node, self.ctx, self.skin);
        }
        let layout = Box::new(HostedLayout::new(node, self.ctx, self.skin));
        host::hosted(child, HostedLayout::Transformed(pose, layout), self.skin)
    }

    fn illustrated(
        &mut self,
        path: InternId,
        frame: ArtFrame,
        spec: Option<&ControlSpec>,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Option<Self::Output> {
        let route = self.ctx.ui.route(path);
        let name = self.ctx.ui.resolve(path);
        let skin = self.skin.at(name);
        let mut painter = Illustrated::new(skin, spec, size);
        let policy = self.ctx.ui.press_policy(route);
        let plan = policy.map(|p| HostedControlPlan::illustrated(route, p, &frame, &mut painter));
        let (grip, event) = Illustrated::input(&frame);
        let paint = Paint::pooled(painter, frame, skin, &self.ctx.ui.draw_buffers)
            .recording(self.ctx.presentation.and_then(|p| p.recording(name)))
            .posed(transform);
        Some(match plan {
            Some(plan) => self.activation(path, plan, paint.view(), transform),
            None => Gesture::with_grip(route, paint, grip, event),
        })
    }

    fn measured(&mut self, plan: MeasuredPlan, branches: Vec<Self::Output>) -> Self::Output {
        let size = Size::new(
            Length::from(solve::over(plan.size.w, solve::Length::Fill)),
            Length::from(solve::over(plan.size.h, solve::Length::Fill)),
        );
        Measured::new(branches, plan, size).into()
    }

    fn modal(
        &mut self,
        modal: DocumentModal<'_>,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        let content = if modal.is_open() {
            content(self)
        } else {
            Space::new().into()
        };
        Modal::new(
            content,
            modal.is_open(),
            crate::hosts::event::control_event(
                self.ctx.ui.route(modal.path()),
                ControlAction::Activate,
            ),
            self.skin,
        )
        .into()
    }

    fn module(
        &mut self,
        mut module: DocumentModule<'_>,
        content: Option<Self::Output>,
    ) -> Self::Output {
        let instance = self.ctx.ui.resolve(module.instance());
        let content = content.unwrap_or_else(|| Space::new().into());
        let chrome_hosted = module.chrome_hosted();
        let child = ModuleChrome::builder()
            .content(content)
            .header(header_path(instance))
            .maybe_title(module.title().map(|id| self.ctx.ui.resolve(id)))
            .maybe_chip(module.chip().map(|id| self.ctx.ui.resolve(id)))
            .assign(
                module
                    .assign()
                    .iter()
                    .map(|id| self.ctx.ui.resolve(*id))
                    .collect(),
            )
            .style(module.chrome())
            .frame(module.frame())
            .corners(module.corners())
            .round(module.round())
            .maybe_footer(module.take_footer())
            .input_owner(if chrome_hosted {
                InputOwner::Engine
            } else {
                InputOwner::Leaf
            })
            .collapsed(module.collapsed())
            .skin(self.skin)
            .build()
            .view();
        if chrome_hosted {
            host::module_host(
                child,
                host::ModuleHost {
                    instance,
                    chrome: module.chrome(),
                    collapsed: module.collapsed(),
                    drop: module.takes_drops().then(|| drop_outline(self.skin)),
                    os_hovered: module.takes_drops() && self.ctx.os_drop_zone() == Some(instance),
                },
            )
        } else {
            child
        }
    }

    fn placed(&mut self, placement: PlacedMount<'_>, child: Self::Output) -> Self::Output {
        placed(
            self.ctx.ui.route(placement.path).to_owned(),
            placement.at,
            placement.write.is_some(),
            placement.snap,
            child,
        )
    }

    fn popover(
        &mut self,
        popover: DocumentPopover<'_>,
        anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        let content = if popover.is_open() {
            content(self)
        } else {
            Space::new().into()
        };
        let mut element = Anchored::new(
            anchor,
            content,
            popover.is_open(),
            Placement {
                at: popover.at(),
                align: popover.align(),
            },
            crate::hosts::event::control_event(
                self.ctx.ui.route(popover.path()),
                ControlAction::Activate,
            ),
            self.skin,
        );
        element.selected = popover
            .choices
            .and_then(|rows| rows.selected.map(|id| (self.ctx.ui.route(id), rows.count)));
        apply_size(Rendered::leading(element.into()), popover.size())
    }

    fn pressable(
        &mut self,
        path: InternId,
        presses: Presses,
        owner: InputOwner,
        child: Self::Output,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output {
        let element = if owner == InputOwner::Engine && !self.ctx.ui.delegates_input(path) {
            widget::mouse_area(child)
                .interaction(Interaction::Pointer)
                .into()
        } else {
            let plan = HostedControlPlan::pressable(self.ctx, path, presses);
            self.activation(path, plan, child, transform)
        };
        apply_size(Rendered::leading(element), size)
    }

    /// The viewport is the declared box; the child keeps whatever height it
    /// asked for and iced moves it under that window.
    ///
    /// The box goes to the viewport itself, not a wrapping container. A
    /// scrollable shrinks to its content. A fill container would centre that
    /// content, so the first row starts below the top by half the unused page.
    ///
    /// The window is this toolkit's own, not the one iced ships. Its offset is
    /// the same neutral window the retained host keeps. Both draw the skin
    /// indicator, not a host-theme bar the other host cannot match.
    fn scroll(
        &mut self,
        id: InternId,
        child: Self::Output,
        section: Option<[Self::Output; 2]>,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        let (width, height) = content_size(size);
        let path = self.ctx.ui.resolve(id);
        Viewport::new(child, width, height, self.skin.at(path))
            .section(section)
            .bind(path, self.ctx.scroll(path))
            .into()
    }

    fn slot(
        &mut self,
        children: Vec<GroupMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        let element = container(
            Flex::column(children)
                .spacing(self.skin.layout.grid_gap)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .into();
        apply_size(Rendered::leading(element), size)
    }

    fn split(
        &mut self,
        axis: Axis,
        measure: Option<MeasureAxis>,
        children: Vec<SplitMount<Self::Output>>,
    ) -> Self::Output {
        let cells = children.into_iter().map(|cell| {
            let declared = solve::cell(axis, cell.size);
            (
                cell.output,
                Size::new(declared.width.into(), declared.height.into()),
                cell.weight,
                cell.band,
            )
        });
        let flex = match axis {
            Axis::Horizontal => Flex::row_weighted(cells),
            Axis::Vertical => Flex::column_weighted(cells),
        };
        container(
            flex.measure(measure)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn stage(
        &mut self,
        children: Vec<StageMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        stage(children, size)
    }

    fn window(&mut self, content: Self::Output, resize_edges: bool) -> Self::Output {
        if resize_edges {
            window_layers(content, resize_edges, self.skin)
        } else {
            content
        }
    }
}

/// Builds stage layers with the declared box on `Stack` itself, matching retained
/// `NodeLayout::Stage`. A blank first layer takes the stack's tight size offer,
/// leaving authored children the loose offer used by the retained host. Floating
/// children follow in-flow children and never size the stack.
fn stage<'a>(
    children: Vec<StageMount<Element<'a, Published>>>,
    size: Option<SizeSpec>,
) -> Element<'a, Published> {
    let count = children.len();
    let (in_flow, floating): (Vec<_>, Vec<_>) =
        children.into_iter().partition(|child| !child.floats);
    let bare = in_flow.is_empty();
    let children = in_flow
        .into_iter()
        .chain(floating)
        .map(|child| child.output);
    let size = match (size, bare) {
        (Some(size), _) => size,
        (None, false) => {
            let layers: Vec<_> = children.collect();
            let hint = layers[0].as_widget().size_hint();
            return Stack::from_vec(layers)
                .width(hint.width)
                .height(hint.height)
                .into();
        }
        (None, true) => SizeSpec::FILL,
    };
    let mut layers: Vec<Element<'a, Published>> = Vec::with_capacity(count + 1);
    layers.push(Element::from(Space::new()));
    layers.extend(children);
    Stack::from_vec(layers)
        .width(Length::from(solve::over(size.w, solve::Length::Shrink)))
        .height(Length::from(solve::over(size.h, solve::Length::Shrink)))
        .into()
}

fn content_size(size: Option<SizeSpec>) -> (Length, Length) {
    size.map_or((Length::Fill, Length::Fill), |size| {
        (
            Length::from(solve::over(size.w, solve::Length::Fill)),
            Length::from(solve::over(size.h, solve::Length::Fill)),
        )
    })
}

const fn column_alignment(align: TextAlign) -> Alignment {
    match align {
        TextAlign::Start => Alignment::Start,
        TextAlign::Center => Alignment::Center,
        TextAlign::End => Alignment::End,
    }
}

#[cfg(test)]
mod tests {
    use iced::{
        Pixels, Renderer,
        advanced::{
            layout::{Layout, Limits},
            widget::Tree,
        },
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_tiny_skia::Renderer as TinySkiaRenderer;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        iced::fonts::SANS,
        ids::{Interner, SourceUri},
        render::{ReadValue, Reads, document::probe},
        size::Dim,
    };

    mod consts {
        pub(super) const CHILD: f32 = 96.0;
    }

    #[kithara::test]
    fn a_node_declaring_no_box_takes_the_whole_room() {
        assert_eq!(content_size(None), (Length::Fill, Length::Fill));
    }

    #[kithara::test]
    fn a_declared_box_maps_each_axis_on_its_own() {
        assert_eq!(
            content_size(Some(SizeSpec::new(Dim::Fixed(40.0), Dim::Shrink))),
            (Length::Fixed(40.0), Length::Shrink)
        );
    }

    fn document_children(count: usize) -> Vec<Size> {
        let children = (0..count)
            .map(|_| StageMount {
                block: None,
                floats: false,
                output: apply_size(
                    Rendered::leading(Space::new().into()),
                    Some(SizeSpec::new(
                        Dim::Fixed(consts::CHILD),
                        Dim::Fixed(consts::CHILD),
                    )),
                ),
            })
            .collect();
        let stage_height = consts::CHILD + 16.0;
        let mut element = stage(
            children,
            Some(SizeSpec::new(Dim::Fill, Dim::Fixed(stage_height))),
        );
        let renderer: Renderer =
            FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)));
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, Size::new(600.0, stage_height)),
        );
        let boxes: Vec<Size> = Layout::new(&node)
            .children()
            .map(|child| child.bounds().size())
            .collect();

        boxes[boxes.len() - count..].to_vec()
    }

    #[kithara::test]
    fn a_stage_lays_two_children_that_asked_for_one_box_into_the_same_box() {
        let boxes = document_children(2);

        assert_eq!(boxes[0], boxes[1]);
    }

    #[kithara::test]
    fn the_child_a_document_wrote_first_keeps_the_box_it_asked_for() {
        assert_eq!(
            document_children(2)[0],
            Size::new(consts::CHILD, consts::CHILD)
        );
    }

    #[kithara::test]
    fn a_stages_only_child_keeps_the_box_it_asked_for() {
        assert_eq!(
            document_children(1)[0],
            Size::new(consts::CHILD, consts::CHILD)
        );
    }

    #[kithara::test]
    fn a_viewport_puts_its_content_at_its_own_top() {
        struct Silent;

        impl Reads for Silent {
            fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
                None
            }
        }

        let window = consts::CHILD + 64.0;
        let silent = Silent;
        let mut host = IcedHost::new(probe(&silent), builtin::skin());
        let mut interner = Interner::new(1024);
        let id = interner
            .intern("pages", &SourceUri("tree-test.ron".to_owned()))
            .unwrap_or_else(|error| panic!("the viewport path must intern: {error}"));
        let child = apply_size(
            Rendered::leading(Space::new().into()),
            Some(SizeSpec::new(Dim::Fill, Dim::Fixed(consts::CHILD))),
        );
        let mut element = host.scroll(id, child, None, Some(SizeSpec::new(Dim::Fill, Dim::Fill)));
        let renderer: Renderer =
            FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)));
        let mut tree = Tree::new(element.as_widget());

        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, Size::new(600.0, window)),
        );

        let content = Layout::new(&node)
            .children()
            .next()
            .expect("the viewport lays out the content it was given");
        assert_eq!(content.bounds().y, 0.0);
    }
}
