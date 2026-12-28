use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use masonry::{
    accesskit::TreeUpdate,
    app::{RenderRoot, RenderRootOptions, RenderRootSignal},
    core::{CursorIcon, ErasedAction, Handled, TextEvent, Widget, WidgetId},
    kurbo::Point,
    ui_events::{
        keyboard::{Key, NamedKey},
        pointer::PointerInfo,
    },
    vello::Scene,
};
use num_traits::cast::AsPrimitive;
use thiserror::Error;

use super::geometry::Contact;
#[cfg(feature = "capture")]
use crate::draw::Rgba;
use crate::{
    draw::Rect,
    hosts::drag::DragSession,
    interact::{
        Input, Modifiers, PointerInput,
        masonry::{changes_modifiers, portable_modifiers, portable_text_input},
    },
    layout::{GeometryError, Insets},
    masonry::{
        external::ExternalImageDeclaration,
        rack::Racks,
        retained::{custom::HostAction, node::Node, picker::HostedEngine},
        shader::ShaderDeclaration,
        vis::VisDeclaration,
        widgets::built::{
            BlockRegistration, MasonryNode, NodeBox, PopoverRegistration, Registrations, RootParts,
            Watched, WindowTracker, Within, installed_at, stack_modals_on_top,
        },
    },
};

/// A Masonry render root with native-layer synchronization and typed actions.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct MasonryRoot<Action> {
    pub(super) window: Option<WindowTracker>,
    signals: Rc<RefCell<VecDeque<RenderRootSignal>>>,
    #[field(get, vis = "pub")]
    pub(super) root: RenderRoot,
    pub(super) actions: Vec<Action>,
    pub(super) blocks: Vec<Within<BlockRegistration>>,
    pub(super) boxes: Vec<Rc<NodeBox>>,
    pub(super) engines: Vec<Within<Rc<HostedEngine>>>,
    native: Vec<WidgetId>,
    vis: Vec<Rc<NodeBox>>,
    pub(super) platform: Vec<RenderRootSignal>,
    pub(super) popovers: Vec<Within<PopoverRegistration>>,
    pub(super) racks: Racks,
    pub(super) watched: Vec<Within<Watched>>,
    /// The document this root holds draws a different picture at a later
    /// moment, so a frame it finished has to be followed by another.
    ///
    /// The tree answers for the widgets it owns: a leaf that repaints of its own
    /// accord asks for the next frame through it. What the tree cannot answer
    /// is the document, whose values are read afresh against a clock the host
    /// advances. The tree is only ever told what this frame turned out to be.
    /// It is never told that the next one will differ. So the document says so
    /// here, or it is drawn once and then only when something unrelated wakes
    /// the window.
    #[field(with, vis = "pub")]
    animates: bool,
    #[field(get(copy), vis = "pub(crate)")]
    modifiers: Modifiers,
    pub(super) drag: DragSession,
    pub(super) double_click: bool,
    pub(super) moved: bool,
    pub(super) scale: f64,
    pub(super) reserved: Insets,
    pub(super) contact: Option<Contact>,
    pub(super) cancelled: Option<PointerInfo>,
    pub(super) reset_pointers: bool,
}

/// Failure to recover the host's declared action type from a Masonry signal.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MasonryRootError {
    #[error(transparent)]
    Geometry(#[from] GeometryError),
    #[error("foreign Masonry widget emitted action type `{actual}`")]
    ForeignAction { actual: &'static str },
    #[error("Masonry host mapped `{actual}` while the root expects `{expected}`")]
    MappedAction {
        actual: &'static str,
        expected: &'static str,
    },
}

impl<Action> MasonryRoot<Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    /// Creates the real render root, installs its native layers, and owns all signals.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] if a foreign widget emits an action that
    /// cannot be recovered as the declared host action.
    pub fn new(
        node: MasonryNode<Action>,
        options: RenderRootOptions,
    ) -> Result<Self, MasonryRootError> {
        GeometryError::scale(options.scale_factor)?;
        let (mut base, mut layers, registrations, boxes, native, window) = RootParts::from(node);
        let reserved = Insets::default();
        if let Some(mut design) = base.widget.design() {
            design.fit = design.viewport.fit_surface(
                (options.size.width, options.size.height),
                options.scale_factor,
                reserved,
            )?;
            base.widget.set_design(design);
        }
        let Registrations {
            watched,
            blocks,
            mut popovers,
            engines,
            racks,
            vis,
            ..
        } = registrations;
        stack_modals_on_top(&mut layers, &mut popovers, window.as_ref());
        let scale = options.scale_factor;
        let signals = Rc::new(RefCell::new(VecDeque::new()));
        let sink = Rc::clone(&signals);
        let root = RenderRoot::new(
            base.erased(),
            move |signal| sink.borrow_mut().push_back(signal),
            options,
        );
        let mut this = Self {
            engines,
            scale,
            reserved,
            contact: None,
            cancelled: None,
            reset_pointers: false,
            boxes,
            popovers,
            blocks,
            watched,
            native,
            vis,
            window,
            root,
            signals,
            actions: Vec::new(),
            animates: false,
            moved: false,
            platform: Vec::new(),
            racks: Racks::new(racks),
            double_click: false,
            modifiers: Modifiers::default(),
            drag: DragSession::default(),
        };
        this.sync_popovers();
        for layer in layers {
            this.root.add_layer(layer, Point::ORIGIN);
        }
        this.sync_popovers();
        this.sync()?;
        Ok(this)
    }

    /// Satisfies the redraw signals covered by a completed frame.
    ///
    /// Returns whether an animation frame, rather than an ordinary redraw, was
    /// requested. Every unrelated platform signal remains queued in order.
    pub fn complete_frame(&mut self) -> bool {
        let animation = complete_frame_signals(&mut self.platform);
        animation || self.animates || std::mem::take(&mut self.moved)
    }

    pub(crate) fn editing_text(&self) -> bool {
        self.root
            .focused_widget()
            .and_then(|id| self.read_widget(id, |node: &Node| Some(node.accepts_text_input())))
            == Some(true)
    }

    /// The device pictures the shown custom widgets drew into the scene, each
    /// once. A stashed widget's last paint is not part of the scene.
    pub(crate) fn external_images(&self) -> Vec<ExternalImageDeclaration> {
        let shown = self.native.iter().filter_map(|id| {
            let widget = self.root.get_widget(*id)?.downcast::<Node>()?;
            (!widget.ctx().is_stashed()).then(|| widget.external_images().to_vec())
        });
        let mut images: Vec<ExternalImageDeclaration> = Vec::new();
        for image in shown.flatten() {
            if !images.contains(&image) {
                images.push(image);
            }
        }
        images
    }

    /// Dispatches one keyboard or input-method event.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn handle_text_event(&mut self, event: TextEvent) -> Result<Handled, MasonryRootError> {
        self.update_modifiers(&event);
        if self.suspended() {
            return Ok(Handled::No);
        }
        let dismiss = matches!(
            &event,
            TextEvent::Keyboard(event)
                if event.state.is_down() && event.key == Key::Named(NamedKey::Escape)
        );
        let kept = !matches!(event, TextEvent::WindowFocusChange(_))
            && !changes_modifiers(&event)
            && self.surface_shuts_out(self.root.focused_widget(), true);
        let key = matches!(event, TextEvent::Keyboard(_)).then(|| event.clone());
        let mut handled = if kept {
            Handled::No
        } else {
            self.root.handle_text_event(event)
        };
        if handled == Handled::No && key.as_ref().is_some_and(|key| self.offer_rack(key)) {
            handled = Handled::Yes;
        }
        self.sync_popovers();
        self.sync()?;
        if handled == Handled::No
            && dismiss
            && let Some(action) = self
                .popovers
                .iter()
                .rev()
                .find(|popover| popover.item.state.standing().is_some())
                .map(|popover| (popover.item.dismiss)())
        {
            self.push_action(Box::new(action))?;
            return Ok(Handled::Yes);
        }
        Ok(if kept { Handled::Yes } else { handled })
    }

    pub(crate) fn hint_of(&self, id: WidgetId) -> Option<String> {
        self.read_widget(id, |node: &Node| node.hint().map(str::to_owned))
    }

    pub(crate) fn hovered_hint(&self, candidates: &[WidgetId]) -> Option<(String, Rect)> {
        candidates.iter().rev().find_map(|id| {
            let widget = self.root.get_widget(*id)?.downcast::<Node>()?;
            if widget.ctx().is_stashed() || !widget.inner().hovered() {
                return None;
            }
            let text = widget.inner().hint()?.to_owned();
            let bounds = self.anchor_box(*id)?;
            let anchor = Rect {
                x: bounds.x0.as_(),
                y: bounds.y0.as_(),
                w: (bounds.x1 - bounds.x0).as_(),
                h: (bounds.y1 - bounds.y0).as_(),
            };
            Some((text, anchor))
        })
    }

    #[cfg(feature = "capture")]
    pub(crate) fn ink_of(&self, id: WidgetId) -> Option<Rgba> {
        self.read_widget(id, Node::ink)
    }

    /// Repaints what the application installed at `path` with
    /// [`MasonryHost::with_custom`](crate::render::masonry::MasonryHost::with_custom) after it
    /// changed state the host cannot see, which such a widget otherwise idles
    /// on. One redraw follows, and frames only while its `repaint` asks for
    /// them; it is not measured again. Returns whether anything is installed.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn invalidate(&mut self, path: &str) -> Result<bool, MasonryRootError> {
        let installed = installed_at(&self.watched, path);
        for id in &installed {
            self.root.edit_widget(*id, Node::invalidate);
        }
        self.sync()?;
        Ok(!installed.is_empty())
    }

    /// Reports whether Masonry requested another paint or animation frame.
    pub fn needs_frame(&self) -> bool {
        frame_requested(&self.platform) || self.animates || self.moved
    }

    /// Offers a key to the rack that holds the keys, and answers whether the
    /// rack took it.
    fn offer_rack(&mut self, event: &TextEvent) -> bool {
        let Some(key @ Input::KeyPressed { .. }) = portable_text_input(event) else {
            return false;
        };
        let rack = self.racks.holder();
        if self.surface_shuts_out(rack, false) {
            return false;
        }
        let Some(rack) = rack else {
            return false;
        };
        let outcome = self.root.edit_widget(rack, |mut widget| {
            Node::take_key(&mut widget.downcast::<Node>(), key)
        });
        if outcome.has_value() {
            if let Some(owner) = self.contact_owner()
                && owner != rack
                && self
                    .root
                    .get_widget(rack)
                    .is_some_and(|widget| widget.find_widget_by_id(owner).is_some())
            {
                self.cancel_for_layout();
            }
            self.root
                .edit_widget(rack, |mut widget| widget.ctx.request_layout());
        }
        outcome.is_captured()
    }

    pub(super) fn push_action(&mut self, action: ErasedAction) -> Result<(), MasonryRootError> {
        let actual = action.type_name();
        let host = action
            .downcast::<HostAction>()
            .map_err(|_| MasonryRootError::ForeignAction { actual })?;
        let actual = host.type_name();
        let action = (*host)
            .downcast::<Action>()
            .map_err(|_| MasonryRootError::MappedAction {
                actual,
                expected: std::any::type_name::<Action>(),
            })?;
        self.actions.push(action);
        Ok(())
    }

    pub(super) fn read_widget<W: Widget, T>(
        &self,
        id: WidgetId,
        read: impl FnOnce(&W) -> Option<T>,
    ) -> Option<T> {
        read(self.root.get_widget(id)?.downcast::<W>()?.inner())
    }

    /// Renders the current tree and applies signals emitted during paint.
    ///
    /// # Errors
    ///
    /// Returns [`MasonryRootError`] when a widget violates the typed action contract.
    pub fn redraw(&mut self) -> Result<(Scene, Option<TreeUpdate>), MasonryRootError> {
        let rendered = self.root.redraw();
        self.sync()?;
        Ok(rendered)
    }

    pub(crate) fn shader_declarations(&self) -> Vec<ShaderDeclaration> {
        self.native
            .iter()
            .filter_map(|id| {
                let widget = self.root.get_widget(*id)?.downcast::<Node>()?;
                if widget.ctx().is_stashed() {
                    return None;
                }
                widget.shader_declaration()
            })
            .collect()
    }

    pub(super) fn sync(&mut self) -> Result<(), MasonryRootError> {
        self.sync_boxes();
        self.sync_outlines();
        self.sync_menus();
        loop {
            let pending = {
                let mut signals = self.signals.borrow_mut();
                if signals.is_empty() {
                    break;
                }
                signals.drain(..).collect::<Vec<RenderRootSignal>>()
            };
            for signal in pending {
                match signal {
                    RenderRootSignal::Action(action, _) => self.push_action(action)?,
                    RenderRootSignal::NewLayer(layer, position) => {
                        self.root.add_layer(layer, position);
                    }
                    RenderRootSignal::RemoveLayer(id) => self.root.remove_layer(id),
                    RenderRootSignal::RepositionLayer(id, position) => {
                        self.root.reposition_layer(id, position);
                    }
                    signal => self.platform.push(signal),
                }
            }
        }
        Ok(())
    }

    /// Repaints the layer of every engine whose menu has changed.
    ///
    /// The menu is drawn above the tree by a layer of its own. The widget that
    /// routed the press cannot mark that layer. From Masonry's side, a press
    /// that opens a menu is a press that changed nothing on screen.
    pub(super) fn sync_menus(&mut self) {
        let changed: Vec<WidgetId> = self
            .engines
            .iter()
            .filter_map(|engine| engine.item.take_changed_menu())
            .collect();
        for layer in changed {
            self.root.edit_widget(layer, |mut layer| {
                layer.ctx.request_paint_only();
            });
        }
    }

    /// Takes all concrete actions emitted since the previous call.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// Takes the cursor the tree last asked its window to show, if it asked.
    ///
    /// Every cursor the tree resolves reaches a host this way. That includes
    /// the shape a widget answers a hover with, the resize edge, the text
    /// caret, and the shape [`Self::show_cursor`] takes from a router. A host
    /// that never reads them shows one cursor for the life of its window. It
    /// also keeps them queued forever, so a window runner takes them here. Only
    /// the last one is worth showing. Every other platform signal is left where
    /// it stands.
    pub fn take_cursor(&mut self) -> Option<CursorIcon> {
        let mut cursor = None;
        self.platform.retain(|signal| {
            let RenderRootSignal::SetCursor(icon) = signal else {
                return true;
            };
            cursor = Some(*icon);
            false
        });
        cursor
    }

    /// Takes non-layer, non-action signals for the platform runner.
    pub fn take_platform_signals(&mut self) -> Vec<RenderRootSignal> {
        std::mem::take(&mut self.platform)
    }

    pub(crate) fn tell_modifiers(&mut self, held: Modifiers) {
        if std::mem::replace(&mut self.modifiers, held) != held {
            for engine in &self.engines {
                engine
                    .item
                    .route(Input::ModifiersChanged(held), None, None, None);
            }
        }
    }

    fn update_modifiers(&mut self, event: &TextEvent) {
        if let TextEvent::Keyboard(key) = event {
            self.tell_modifiers(portable_modifiers(key.modifiers));
        } else if matches!(event, TextEvent::WindowFocusChange(false)) {
            self.modifiers = Modifiers::default();
            self.drag = DragSession::default();
            let cancel = Input::Pointer(PointerInput::cancel_every());
            for engine in &self.engines {
                engine.item.route(cancel, None, None, None);
            }
        }
    }

    pub(crate) fn vis_declarations(&self) -> Vec<VisDeclaration> {
        let clip = self.root.get_layer_root(0).ctx().clip_path();
        self.vis
            .iter()
            .filter_map(|stood| {
                let frame = self.read_widget(stood.node, Node::vis_frame)?;
                let bounds = stood.area.get();
                let vis =
                    VisDeclaration::logical(frame, [bounds.x0, bounds.y0, bounds.x1, bounds.y1])?;
                stood.clip(clip).map_or(Some(vis), |area| vis.clipped(area))
            })
            .collect()
    }
}

fn complete_frame_signals(signals: &mut Vec<RenderRootSignal>) -> bool {
    let mut animation = false;
    signals.retain(|signal| match signal {
        RenderRootSignal::RequestRedraw => false,
        RenderRootSignal::RequestAnimFrame => {
            animation = true;
            false
        }
        _ => true,
    });
    animation
}

fn frame_requested(signals: &[RenderRootSignal]) -> bool {
    signals.iter().any(|signal| {
        matches!(
            signal,
            RenderRootSignal::RequestRedraw | RenderRootSignal::RequestAnimFrame
        )
    })
}

#[cfg(test)]
mod frame_signal_tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn ordinary_redraw_does_not_schedule_another_frame() {
        let mut signals = vec![RenderRootSignal::RequestRedraw];

        assert!(!complete_frame_signals(&mut signals));
        assert!(signals.is_empty());
    }

    #[kithara::test]
    fn animation_request_schedules_another_frame() {
        let mut signals = vec![RenderRootSignal::RequestAnimFrame];

        assert!(complete_frame_signals(&mut signals));
        assert!(signals.is_empty());
    }

    #[kithara::test]
    fn only_redraw_and_animation_signals_need_a_frame() {
        let no_frame = [RenderRootSignal::StartIme, RenderRootSignal::EndIme];
        let redraw = [RenderRootSignal::RequestRedraw];
        let animation = [RenderRootSignal::RequestAnimFrame];

        assert!(!frame_requested(&no_frame));
        assert!(frame_requested(&redraw));
        assert!(frame_requested(&animation));
    }

    #[kithara::test]
    fn satisfied_signals_are_removed_and_unrelated_signals_keep_their_order() {
        let mut signals = vec![
            RenderRootSignal::StartIme,
            RenderRootSignal::RequestRedraw,
            RenderRootSignal::EndIme,
            RenderRootSignal::RequestAnimFrame,
            RenderRootSignal::TakeFocus,
        ];

        assert!(complete_frame_signals(&mut signals));
        assert!(matches!(
            signals.as_slice(),
            [
                RenderRootSignal::StartIme,
                RenderRootSignal::EndIme,
                RenderRootSignal::TakeFocus
            ]
        ));
    }
}
