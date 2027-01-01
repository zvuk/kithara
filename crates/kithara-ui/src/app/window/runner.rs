use futures_lite::future;
use kithara_platform::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, WallInstant},
};
use masonry::vello::{
    AaConfig, AaSupport, RenderParams, Renderer, RendererOptions,
    util::{RenderContext, RenderSurface},
    wgpu::{
        CommandEncoderDescriptor, CompositeAlphaMode, PresentMode, SurfaceError,
        TextureViewDescriptor,
    },
};
use num_traits::cast::AsPrimitive;
use window_clipboard::Clipboard;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{
        ElementState, Ime as WinitIme, KeyEvent as WinitKeyEvent, Modifiers as WinitModifiers,
        MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent,
    },
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key as WinitKey, KeyCode, NamedKey as WinitNamedKey, PhysicalKey},
    window::{Fullscreen, ResizeDirection, Window, WindowId},
};

use super::super::{
    embed::Ui,
    frame::Frame,
    neutral::{App, Config, RunError},
    target,
    target::consts::FORMAT,
};
use crate::{
    backends::paint_color,
    draw::{Pt, TRANSPARENT},
    interact::{
        Input, InputMethod, Key, MOUSE, Modifiers, PointerButton, PointerId, PointerInput,
        PointerPhase, Scroll,
    },
    masonry::{external::Placeholders, shader::ShaderPass, vis::VisPass},
    render::{OsFileEvent, WindowCommand, WindowEdge},
};

/// Opens a window of `size` logical points and runs `app` in it until the
/// window closes.
///
/// # Errors
/// Returns [`RunError`] if the event loop cannot be built or fails.
pub fn run<Application>(
    mut app: Application,
    config: Config<'_>,
    size: (u32, u32),
) -> Result<(), RunError>
where
    Application: App,
{
    let event_loop = EventLoop::<()>::with_user_event()
        .build()
        .map_err(|error| RunError::Host(error.to_string()))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = Mutex::new(event_loop.create_proxy());
    app.set_waker(Arc::new(move || {
        let _ = proxy.lock().send_event(());
    }));
    let mut runner = Runner {
        config,
        size,
        app: Some(app),
        live: None,
    };
    event_loop
        .run_app(&mut runner)
        .map_err(|error| RunError::Host(error.to_string()))
}

struct Live<'config, Application> {
    /// Drops before the window whose display handle it borrows.
    clipboard: Option<Clipboard>,
    window: Arc<Window>,
    clicks: Clicks,
    frames: FrameClock,
    modifiers: Modifiers,
    pointer: PhysicalPosition<f64>,
    pointer_known: bool,
    placeholders: Placeholders,
    context: RenderContext,
    surface: RenderSurface<'static>,
    renderer: Renderer,
    shaders: ShaderPass,
    ui: Ui<'config, Application>,
    vis: VisPass,
    recovery_redraw_latched: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SurfaceRecovery {
    Retry,
    Reconfigure,
    Stop,
}

pub(super) struct FrameClock {
    last: WallInstant,
}

impl FrameClock {
    pub(super) const fn new(now: WallInstant) -> Self {
        Self { last: now }
    }

    pub(super) fn step(&mut self, now: WallInstant) -> Duration {
        let elapsed = now.saturating_duration_since(self.last);
        self.last = now;
        elapsed
    }
}

pub(super) fn wake_at(
    last: WallInstant,
    elapsed: Duration,
    app: Option<Duration>,
    transition: Option<Duration>,
) -> Option<WallInstant> {
    let deadline = app.into_iter().chain(transition).min()?;
    last.checked_add(deadline.saturating_sub(elapsed))
}

pub(super) const fn surface_recovery(error: &SurfaceError) -> SurfaceRecovery {
    match error {
        SurfaceError::Timeout => SurfaceRecovery::Retry,
        SurfaceError::Outdated | SurfaceError::Lost => SurfaceRecovery::Reconfigure,
        SurfaceError::OutOfMemory | SurfaceError::Other => SurfaceRecovery::Stop,
    }
}

/// Multi-click counting. Winit reports presses, not clicks. The run of
/// presses that count as one gesture is recognised here, once, for every
/// control, rather than in each of them.
#[derive(Default)]
pub(super) struct Clicks {
    last: Option<(PhysicalPosition<f64>, Instant)>,
    count: u8,
}

impl Clicks {
    const SLOP: f64 = 5.0;
    const WINDOW: Duration = Duration::from_millis(500);

    pub(super) fn press(&mut self, at: PhysicalPosition<f64>, now: Instant) -> u8 {
        let repeat = self.last.is_some_and(|(previous, when)| {
            now.duration_since(when) <= Self::WINDOW
                && (previous.x - at.x).abs() <= Self::SLOP
                && (previous.y - at.y).abs() <= Self::SLOP
        });
        self.count = if repeat {
            self.count.saturating_add(1)
        } else {
            1
        };
        self.last = Some((at, now));
        self.count
    }
}

struct Runner<'config, Application> {
    size: (u32, u32),
    config: Config<'config>,
    app: Option<Application>,
    live: Option<Live<'config, Application>>,
}

impl<Application> ApplicationHandler for Runner<'_, Application>
where
    Application: App,
{
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(live) = &mut self.live else {
            return;
        };
        let next = wake_at(
            live.frames.last,
            live.ui.clock().elapsed,
            live.ui.app().next_wake(),
            live.ui
                .next_transition_deadline()
                .into_iter()
                .chain(live.ui.next_press_deadline())
                .min(),
        );
        let flow = match next {
            Some(at) if at <= WallInstant::now() => {
                live.request_redraw();
                ControlFlow::Wait
            }
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        };
        event_loop.set_control_flow(flow);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.live.is_some() {
            return;
        }
        match self.start(event_loop) {
            Ok(live) => self.live = Some(live),
            Err(error) => {
                tracing::error!(%error, "window did not start");
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        if let Some(live) = &mut self.live {
            live.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            event_loop.exit();
            return;
        }
        let Some(live) = &mut self.live else {
            return;
        };
        let now = WallInstant::now();
        let elapsed = now.saturating_duration_since(live.frames.last);
        if live.ui.timestamp_input(elapsed) && !matches!(event, WindowEvent::RedrawRequested) {
            live.request_redraw();
        }
        if matches!(
            event,
            WindowEvent::MouseInput { .. }
                | WindowEvent::Touch(_)
                | WindowEvent::CursorMoved { .. }
                | WindowEvent::Focused(_)
                | WindowEvent::KeyboardInput { .. }
                | WindowEvent::MouseWheel { .. }
        ) {
            live.ui.advance_input(live.frames.step(now));
        }
        match event {
            WindowEvent::Resized(size) => live.resize(size),
            WindowEvent::ScaleFactorChanged { .. } => live.resize(live.window.inner_size()),
            WindowEvent::CursorMoved { position, .. } => {
                live.pointer = position;
                live.pointer_known = true;
                live.point(PointerPhase::Move, None);
            }
            WindowEvent::CursorLeft { .. } => {
                live.pointer_known = false;
                live.point(PointerPhase::Leave, None);
            }
            WindowEvent::HoveredFile(path) => {
                let at = live.logical_pointer();
                live.ui.os_file(OsFileEvent::Hovered { path, at });
                live.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                live.ui.os_file(OsFileEvent::HoverLeft);
                live.request_redraw();
            }
            WindowEvent::DroppedFile(path) => {
                let at = live.logical_pointer();
                live.ui.os_file(OsFileEvent::Dropped { path, at });
                live.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (phase, button) = mouse_event(state, button);
                live.point(phase, Some(button));
            }
            WindowEvent::MouseWheel { delta, .. } => live.wheel(delta),
            WindowEvent::Touch(touch) => live.touch(&touch),
            WindowEvent::Focused(false) => live.ui.blur(),
            WindowEvent::Focused(true) => live.ui.focus(),
            WindowEvent::KeyboardInput { event, .. } => live.key(&event),
            WindowEvent::ModifiersChanged(modifiers) => live.modifiers_changed(modifiers),
            WindowEvent::Ime(event) => live.ime(&event),
            WindowEvent::RedrawRequested => live.draw(),
            _ => {}
        }
        if live.obey(event_loop) {
            event_loop.exit();
        }
    }
}

pub(super) fn mouse_event(
    state: ElementState,
    button: MouseButton,
) -> (PointerPhase, PointerButton) {
    let phase = match state {
        ElementState::Pressed => PointerPhase::Down,
        ElementState::Released => PointerPhase::Up,
    };
    let button = match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle => PointerButton::Auxiliary,
        MouseButton::Back => PointerButton::Back,
        MouseButton::Forward => PointerButton::Forward,
        MouseButton::Other(id) => PointerButton::Other(u32::from(id)),
    };
    (phase, button)
}

/// Turns a physical window pointer into the logical point the UI speaks in.
///
/// A pointer the window has not yet placed, or has left, is unknown. A
/// pointer under a non-positive or non-finite scale factor is also unknown.
/// A pointer whose logical position does not fit a finite `f32` is unknown.
pub(super) fn scale_pointer(pointer: PhysicalPosition<f64>, scale: f64, known: bool) -> Option<Pt> {
    if !known || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let at = logical_point(pointer, scale);
    (at.x.is_finite() && at.y.is_finite()).then_some(at)
}

fn logical_point(pointer: PhysicalPosition<f64>, scale: f64) -> Pt {
    Pt {
        x: (pointer.x / scale).as_(),
        y: (pointer.y / scale).as_(),
    }
}

/// How the compositor is asked to take the frame's alpha, or `None` where it
/// only ever composites an opaque surface.
///
/// The window has no ground of its own, so what the document leaves clear
/// has to reach the desktop behind it. The two names mean the same thing to
/// two graphics stacks. Vulkan calls premultiplied contents `PreMultiplied`.
/// Metal offers only `PostMultiplied` and treats the layer as premultiplied
/// anyway. The host asks for the premultiplied name first. The other name
/// is what Metal answers with.
fn alpha_mode(context: &RenderContext, surface: &RenderSurface<'_>) -> Option<CompositeAlphaMode> {
    let modes = surface
        .surface
        .get_capabilities(context.devices[surface.dev_id].adapter())
        .alpha_modes;
    [
        CompositeAlphaMode::PreMultiplied,
        CompositeAlphaMode::PostMultiplied,
    ]
    .into_iter()
    .find(|mode| modes.contains(mode))
}

const fn resize_direction(edge: WindowEdge) -> ResizeDirection {
    match edge {
        WindowEdge::North => ResizeDirection::North,
        WindowEdge::South => ResizeDirection::South,
        WindowEdge::East => ResizeDirection::East,
        WindowEdge::West => ResizeDirection::West,
        WindowEdge::NorthEast => ResizeDirection::NorthEast,
        WindowEdge::NorthWest => ResizeDirection::NorthWest,
        WindowEdge::SouthEast => ResizeDirection::SouthEast,
        WindowEdge::SouthWest => ResizeDirection::SouthWest,
    }
}

impl<'config, Application> Runner<'config, Application>
where
    Application: App,
{
    fn start(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<Live<'config, Application>, RunError> {
        let app = self
            .app
            .take()
            .ok_or_else(|| RunError::Host("the application was already taken".to_owned()))?;
        let mut attributes = Window::default_attributes()
            .with_decorations(self.config.decorations)
            .with_title(self.config.title)
            .with_transparent(true)
            .with_inner_size(LogicalSize::new(self.size.0, self.size.1));
        if let Some((width, height)) = self.config.min_size {
            attributes = attributes.with_min_inner_size(LogicalSize::new(width, height));
        }
        let window = event_loop
            .create_window(attributes)
            .map_err(|error| RunError::Host(error.to_string()))?;
        window.set_ime_allowed(true);
        let window = Arc::new(window);
        let size = window.inner_size();
        let mut context = RenderContext::new();
        let mut surface = future::block_on(context.create_surface(
            Arc::clone(&window),
            size.width.max(1),
            size.height.max(1),
            PresentMode::AutoVsync,
        ))
        .map_err(|error| RunError::Host(format!("surface: {error}")))?;
        if let Some(mode) = alpha_mode(&context, &surface) {
            surface.config.alpha_mode = mode;
            surface
                .surface
                .configure(&context.devices[surface.dev_id].device, &surface.config);
        }
        let handle = &context.devices[surface.dev_id];
        let renderer = Renderer::new(
            &handle.device,
            RendererOptions {
                use_cpu: false,
                antialiasing_support: AaSupport::area_only(),
                num_init_threads: None,
                pipeline_cache: None,
            },
        )
        .map_err(|error| RunError::Host(format!("vello renderer: {error}")))?;
        let shaders = ShaderPass::new(&handle.device);
        let vis = VisPass::new(&handle.device, FORMAT);

        let scale = window.scale_factor();
        let ui = Ui::new(app, self.config, (size.width, size.height), scale)?;
        // SAFETY: `Live` owns this window and drops `clipboard` before `window`.
        let clipboard = unsafe { Clipboard::connect(window.as_ref()) };
        let clipboard = match clipboard {
            Ok(clipboard) => Some(clipboard),
            Err(error) => {
                tracing::warn!(%error, "system clipboard unavailable");
                None
            }
        };
        let mut live = Live {
            clipboard,
            context,
            renderer,
            shaders,
            surface,
            ui,
            vis,
            window,
            clicks: Clicks::default(),
            frames: FrameClock::new(WallInstant::now()),
            modifiers: Modifiers::default(),
            placeholders: Placeholders::default(),
            pointer: PhysicalPosition::new(0.0, 0.0),
            pointer_known: false,
            recovery_redraw_latched: false,
        };
        live.resize(size);
        Ok(live)
    }
}

impl<Application> Live<'_, Application>
where
    Application: App,
{
    fn clear_recovery_redraw(&mut self) {
        self.recovery_redraw_latched = false;
    }

    fn draw(&mut self) {
        let elapsed = self.frames.step(WallInstant::now());
        self.ui.frame(elapsed);
        if let Some(error) = self.ui.take_transition_error() {
            tracing::error!(%error,"presentation rejected");
        }
        if !self.ui.needs_frame() {
            return;
        }
        let frame = self
            .ui
            .render()
            .inspect_err(|error| tracing::error!(%error, "redraw"));
        if !frame.is_ok_and(|frame| self.present(&frame)) {
            self.ui.presentation.discard_frame();
        } else if self.ui.complete_frame() {
            self.request_redraw();
        }
    }

    fn ime(&mut self, event: &WinitIme) {
        self.ui.input(Input::InputMethod(portable_ime(event)));
        self.request_redraw();
    }

    fn key(&mut self, event: &WinitKeyEvent) {
        let key = portable_key(&event.logical_key, event.physical_key);
        let modifiers = self.modifiers;
        let input = match event.state {
            ElementState::Pressed => Input::KeyPressed {
                key,
                modifiers,
                text: event.text.as_deref(),
            },
            ElementState::Released => Input::KeyReleased { key, modifiers },
        };
        if input.shortcut('v')
            && self.ui.editing_text()
            && let Some(clipboard) = &self.clipboard
            && let Ok(text) = clipboard.read()
        {
            self.ui
                .input(Input::InputMethod(InputMethod::Commit(&text)));
        } else {
            self.ui.input(input);
        }
        self.request_redraw();
    }

    fn modifiers_changed(&mut self, modifiers: WinitModifiers) {
        let state = modifiers.state();
        self.modifiers = Modifiers::new(
            state.alt_key(),
            state.control_key(),
            state.super_key(),
            state.shift_key(),
        );
        self.ui.input(Input::ModifiersChanged(self.modifiers));
        self.request_redraw();
    }

    fn obey(&mut self, _event_loop: &ActiveEventLoop) -> bool {
        if let Some(cursor) = self.ui.take_cursor() {
            self.window.set_cursor(cursor);
        }
        let mut close = false;
        for command in self.ui.take_window_commands() {
            match command {
                WindowCommand::Drag => drop(self.window.drag_window()),
                WindowCommand::Resize(edge) => {
                    drop(self.window.drag_resize_window(resize_direction(edge)));
                }
                WindowCommand::Minimize => self.window.set_minimized(true),
                WindowCommand::ToggleMaximize => {
                    self.window.set_maximized(!self.window.is_maximized());
                }
                WindowCommand::ToggleFullScreen => {
                    let full = self.window.fullscreen().is_some();
                    self.window
                        .set_fullscreen((!full).then(|| Fullscreen::Borderless(None)));
                }
                WindowCommand::Close => close = true,
            }
        }
        close
    }

    /// The logical point of the pointer while the cursor is inside the window.
    fn logical_pointer(&self) -> Option<Pt> {
        scale_pointer(self.pointer, self.window.scale_factor(), self.pointer_known)
    }

    /// Turns the window's physical pointer position into the logical point the
    /// neutral input contract speaks in.
    fn point(&mut self, phase: PointerPhase, button: Option<PointerButton>) {
        let at = logical_point(self.pointer, self.window.scale_factor());
        let clicks = match (button, phase) {
            (Some(PointerButton::Primary), PointerPhase::Down) => {
                self.clicks.press(self.pointer, Instant::now())
            }
            (Some(PointerButton::Primary) | None, _) => self.clicks.count.max(1),
            _ => 1,
        };
        self.ui.input(Input::Pointer(PointerInput::new(
            MOUSE,
            button,
            phase,
            Some(at),
            clicks,
        )));
        self.request_redraw();
    }

    /// Hands one finger in as a pointer of its own.
    fn touch(&mut self, touch: &Touch) {
        let phase = match touch.phase {
            TouchPhase::Started => PointerPhase::Down,
            TouchPhase::Moved => PointerPhase::Move,
            TouchPhase::Ended => PointerPhase::Up,
            TouchPhase::Cancelled => PointerPhase::Cancel,
        };
        let at = logical_point(touch.location, self.window.scale_factor());
        let finger = PointerInput::new(PointerId::finger(touch.id), None, phase, Some(at), 1);
        self.ui.input(Input::Pointer(finger));
        self.request_redraw();
    }

    /// Vello paints into its own `Rgba8Unorm` target; the surface takes whatever
    /// format the platform offers, so the frame is blitted across.
    fn present(&mut self, frame: &Frame) -> bool {
        let size = self.window.inner_size();
        let handle = &self.context.devices[self.surface.dev_id];
        self.shaders.render(
            &handle.device,
            &handle.queue,
            &mut self.renderer,
            frame.shaders(),
        );
        self.placeholders
            .bind(&handle.device, &mut self.renderer, frame.external_images());
        if let Err(error) = self.renderer.render_to_texture(
            &handle.device,
            &handle.queue,
            frame.scene(),
            &self.surface.target_view,
            &RenderParams {
                base_color: paint_color(TRANSPARENT),
                width: size.width,
                height: size.height,
                antialiasing_method: AaConfig::Area,
            },
        ) {
            tracing::error!(%error, "vello render");
            return false;
        }
        self.vis.render(
            &handle.device,
            &handle.queue,
            &self.surface.target_view,
            frame.vis(),
            self.window.scale_factor(),
            [size.width, size.height],
        );
        let frame = match self.surface.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(error) => {
                self.recover_surface(&error);
                return false;
            }
        };
        let view = frame.texture.create_view(&TextureViewDescriptor::default());
        let mut encoder = handle
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("kithara-ui blit"),
            });
        self.surface.blitter.copy(
            &handle.device,
            &mut encoder,
            &self.surface.target_view,
            &view,
        );
        handle.queue.submit([encoder.finish()]);
        frame.present();
        self.clear_recovery_redraw();
        true
    }

    fn reconfigure_surface(&mut self, size: PhysicalSize<u32>) {
        self.context
            .resize_surface(&mut self.surface, size.width, size.height);
        self.replace_target(size);
    }

    fn recover_surface(&mut self, error: &SurfaceError) {
        match surface_recovery(error) {
            SurfaceRecovery::Retry => {
                let redraw_requested = self.request_recovery_redraw();
                tracing::warn!(%error, redraw_requested, "surface frame timed out");
            }
            SurfaceRecovery::Reconfigure => {
                let size = self.window.inner_size();
                if size.width == 0 || size.height == 0 {
                    tracing::warn!(%error, "surface recovery waits for a nonzero resize");
                    return;
                }
                self.reconfigure_surface(size);
                let redraw_requested = self.request_recovery_redraw();
                tracing::warn!(%error, redraw_requested, "surface frame reconfigured");
            }
            SurfaceRecovery::Stop => tracing::error!(%error, "surface frame failed"),
        }
    }

    fn replace_target(&mut self, size: PhysicalSize<u32>) {
        let handle = &self.context.devices[self.surface.dev_id];
        target::replace(&mut self.surface, &handle.device, size.width, size.height);
    }

    fn request_recovery_redraw(&mut self) -> bool {
        if self.recovery_redraw_latched {
            return false;
        }
        self.recovery_redraw_latched = true;
        self.window.request_redraw();
        true
    }

    fn request_redraw(&mut self) {
        self.clear_recovery_redraw();
        self.window.request_redraw();
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        if self.surface.config.width != size.width || self.surface.config.height != size.height {
            self.reconfigure_surface(size);
        } else {
            self.replace_target(size);
        }
        self.ui
            .resize((size.width, size.height), self.window.scale_factor());
        self.request_redraw();
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        self.ui.input(Input::Wheel(match delta {
            MouseScrollDelta::LineDelta(x, y) => Scroll::Lines { x, y },
            MouseScrollDelta::PixelDelta(at) => Scroll::Pixels {
                x: at.x.as_(),
                y: at.y.as_(),
            },
        }));
        self.request_redraw();
    }
}

fn portable_key(key: &WinitKey, physical: PhysicalKey) -> Key<'_> {
    match key {
        WinitKey::Named(WinitNamedKey::ArrowDown) => Key::ArrowDown,
        WinitKey::Named(WinitNamedKey::ArrowLeft) => Key::ArrowLeft,
        WinitKey::Named(WinitNamedKey::ArrowRight) => Key::ArrowRight,
        WinitKey::Named(WinitNamedKey::ArrowUp) => Key::ArrowUp,
        WinitKey::Named(WinitNamedKey::Backspace) => Key::Backspace,
        WinitKey::Named(WinitNamedKey::Delete) => Key::Delete,
        WinitKey::Named(WinitNamedKey::End) => Key::End,
        WinitKey::Named(WinitNamedKey::Enter) => Key::Enter,
        WinitKey::Named(WinitNamedKey::Escape) => Key::Escape,
        WinitKey::Named(WinitNamedKey::Home) => Key::Home,
        WinitKey::Named(WinitNamedKey::PageDown) => Key::PageDown,
        WinitKey::Named(WinitNamedKey::PageUp) => Key::PageUp,
        WinitKey::Named(WinitNamedKey::Space) => Key::Space,
        WinitKey::Named(WinitNamedKey::ContextMenu) => Key::ContextMenu,
        WinitKey::Named(WinitNamedKey::F10) => Key::F10,
        WinitKey::Named(_) | WinitKey::Unidentified(_) | WinitKey::Dead(_) => Key::Other,
        WinitKey::Character(text) if text.as_str() == " " => Key::Space,
        WinitKey::Character(text) => Key::character(text.as_str(), letter(physical)),
    }
}

fn letter(physical: PhysicalKey) -> Option<char> {
    const LETTERS: [(KeyCode, char); 26] = crate::interact::letters!(KeyCode);
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    LETTERS
        .iter()
        .find(|(lettered, _)| *lettered == code)
        .map(|(_, letter)| *letter)
}

fn portable_ime(event: &WinitIme) -> InputMethod<'_> {
    match event {
        WinitIme::Enabled => InputMethod::Opened,
        WinitIme::Preedit(content, selection) => InputMethod::Preedit {
            content,
            selection: *selection,
        },
        WinitIme::Commit(content) => InputMethod::Commit(content),
        WinitIme::Disabled => InputMethod::Closed,
    }
}
